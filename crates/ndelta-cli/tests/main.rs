//! The command-line tool, run as a user runs it: exit status, stdout and stderr of every command,
//! in a pinned environment (no variables, stdin, stdout and stderr not terminals).

#![allow(clippy::unwrap_used, clippy::cast_precision_loss, clippy::cast_possible_truncation)]

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// An empty directory for `name` under cargo's test scratch space.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli").join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn command() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ndelta"));
    c.env_clear();
    c
}

/// Runs the tool with `args` and `stdin`.
fn run<S: AsRef<std::ffi::OsStr>>(args: &[S], stdin: &[u8]) -> Output {
    let mut child = command().args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

fn ndelta<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Output {
    run(args, b"")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Asserts the exit status, and that stderr is empty.
fn ok(o: &Output) {
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(o));
    assert_eq!(stderr(o), "");
}

fn text(seed: u32, lines: u32) -> Vec<u8> {
    (0..lines).flat_map(|i| format!("the {i}th line of version {seed}, with the usual words in it\n").into_bytes()).collect()
}

/// A base, a new version and their delta (level 3) in `dir`.
fn pair(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let (base, new, delta) = (dir.join("base"), dir.join("new"), dir.join("delta"));
    let b = text(1, 3000);
    let mut n = b.clone();
    n.splice(5000..5000, text(2, 40));
    fs::write(&base, &b).unwrap();
    fs::write(&new, &n).unwrap();
    fs::write(&delta, ndelta::encode(&b[..], &n)).unwrap();
    (base, new, delta)
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// `n` with thousands separators, as the tool prints sizes.
fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

mod usage {
    use super::*;

    #[test]
    fn help_is_on_stdout_with_status_0() {
        for args in [&["--help"][..], &["-h"], &["help"]] {
            let o = ndelta(args);
            ok(&o);
            let out = stdout(&o);
            assert!(out.contains("Commands:") && out.contains("Exit status: 0 ok, 1 error"), "{out}");
            assert!(out.lines().count() <= 24, "one screen: {out}");
        }
        for (args, form) in [
            (&["encode", "--help"][..], "ndelta encode [options] BASE NEW"),
            (&["encode", "--help-all"], "Advanced limits"),
            (&["decode", "-h"], "ndelta decode [options] BASE DELTA"),
            (&["info", "--help"], "ndelta info [options] [BASE] DELTA"),
            (&["help", "decode"], "--list FILE"),
            (&["encode", "a", "b", "--bogus", "--help"], "Levels"),
        ] {
            let o = ndelta(args);
            ok(&o);
            assert!(stdout(&o).contains(form), "{args:?}: {}", stdout(&o));
        }
        let encode = stdout(&ndelta(&["encode", "--help"]));
        for fact in ["-4   smaller than -3", "-d DELTA", "--check", "--list FILE", "BASE<TAB>NEW<TAB>DELTA", "--stream", "--threads N", "--help-all", "Exit status"] {
            assert!(encode.contains(fact), "{fact}: {encode}");
        }
        let encode_all = stdout(&ndelta(&["encode", "--help-all"]));
        for fact in ["--no-words", "--xz-high", "--zstd-high", "--history-window N", "--history-bytes SIZE", "--history-refs N", "--limit NAME=VALUE"] {
            assert!(encode_all.contains(fact), "{fact}: {encode_all}");
        }
        let decode = stdout(&ndelta(&["decode", "--help"]));
        for fact in ["--max-output SIZE", "--max-memory SIZE", "--list FILE", "BASE<TAB>NEW<TAB>DELTA", "Examples:"] {
            assert!(decode.contains(fact), "{fact}: {decode}");
        }
        let info = stdout(&ndelta(&["info", "--help"]));
        assert!(info.contains("--json") && info.contains("--decode") && info.contains("--max-memory SIZE"), "{info}");
    }

    #[test]
    fn no_arguments_give_a_short_overview_and_status_2() {
        let o = ndelta::<&str>(&[]);
        assert_eq!(o.status.code(), Some(2));
        assert_eq!(stdout(&o), "");
        let err = stderr(&o);
        assert!(err.lines().count() <= 8 && err.contains("ndelta encode BASE NEW") && err.contains("--help"), "{err}");
    }

    #[test]
    fn version_names_the_version() {
        let o = ndelta(&["--version"]);
        ok(&o);
        let line = stdout(&o);
        assert!(line.starts_with(&format!("ndelta {}", env!("CARGO_PKG_VERSION"))) && line.lines().count() == 1, "{line}");
        assert_eq!(stdout(&ndelta(&["-V"])), line);
    }

    /// A usage error: status 2, nothing on stdout, the message and where help is on stderr.
    fn usage_error(args: &[&str], message: &str, help: &str) {
        let o = ndelta(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", stderr(&o));
        assert_eq!(stdout(&o), "");
        assert_eq!(stderr(&o), format!("ndelta: {message}\nTry '{help}'.\n"), "{args:?}");
    }

    #[test]
    fn usage_errors_are_one_line_with_a_suggestion() {
        usage_error(&["encode", "--levle", "3", "a", "b"], "unknown option --levle (did you mean --level?)", "ndelta encode --help");
        usage_error(&["encdoe", "a", "b"], "unknown command 'encdoe' (did you mean encode?)", "ndelta --help");
        usage_error(&["decode", "--threds", "2", "a", "b"], "unknown option --threds (did you mean --threads?)", "ndelta decode --help");
        usage_error(&["--verison"], "unknown option --verison (did you mean --version?)", "ndelta --help");
        usage_error(&["frobnicate"], "unknown command 'frobnicate'", "ndelta --help");
        usage_error(&["encode", "-7", "a", "b"], "no level 7: the levels are -0 to -6", "ndelta encode --help");
        usage_error(&["encode", "--level", "9", "a", "b"], "no level 9: the levels are -0 to -6", "ndelta encode --help");
        usage_error(&["encode", "a"], "encode needs BASE and NEW (or a history: EARLIER... NEW); given: 'a'", "ndelta encode --help");
        usage_error(&["decode"], "decode needs BASE and DELTA (or a history: EARLIER... DELTA); given: none", "ndelta decode --help");
        usage_error(&["decode", "a", "b", "-o"], "-o needs a path (- for stdout)", "ndelta decode --help");
        usage_error(&["decode", "--threads", "x", "a", "b"], "--threads: not a number: x", "ndelta decode --help");
        usage_error(&["decode", "--max-output", "3Q", "a", "b"], "--max-output: not a size: 3Q (bytes, or with K, M, G or T)", "ndelta decode --help");
        usage_error(&["decode", "--max-memory", "3Q", "a", "b"], "--max-memory: not a size: 3Q (bytes, or with K, M, G or T)", "ndelta decode --help");
        usage_error(&["encode", "--stream=yes", "a", "b"], "--stream takes no value", "ndelta encode --help");
        usage_error(&["decode", "-", "b"], "BASE must be a file, not stdin", "ndelta decode --help");
        usage_error(
            &["encode", "--list", "x", "a"],
            "--list takes every path from its file: ndelta encode [options] --list FILE",
            "ndelta encode --help",
        );
        usage_error(
            &["decode", "--list", "x", "a"],
            "--list takes every path from its file: ndelta decode [options] --list FILE",
            "ndelta decode --help",
        );
        usage_error(&["completions", "tcsh"], "completions for bash, zsh or fish, not 'tcsh'", "ndelta --help");
        // 32-bit builds take index tables up to 2^26 positions.
        let bits = if cfg!(target_pointer_width = "64") { "16 to 30" } else { "16 to 26" };
        usage_error(&["encode", "--limit", "index-bits=40", "a", "b"], &format!("--limit index-bits: 40 is outside {bits}"), "ndelta encode --help-all");
        usage_error(&["encode", "--limit", "index-bits=none", "a", "b"], &format!("--limit index-bits: cannot be none: {bits}"), "ndelta encode --help-all");
        usage_error(&["encode", "--limit", "suffix-array-max=2G", "a", "b"], "--limit suffix-array-max: 2G is outside 1M to 1G", "ndelta encode --help-all");
        usage_error(&["encode", "--limit", "idex-bits=20", "a", "b"], "--limit: no limit named 'idex-bits' (did you mean index-bits?)", "ndelta encode --help-all");
        usage_error(&["encode", "--limit", "xz-memory=lots", "a", "b"], "--limit xz-memory: not a size: lots (bytes, or with K, M, G or T; or none)", "ndelta encode --help-all");
        usage_error(&["encode", "--max-slowdown", "50", "a", "b"], "--max-slowdown: a percentage from 100 to 65535, or none, not 50", "ndelta encode --help-all");
        let o = ndelta(&["encode", "--limit", "index-bits", "a", "b"]);
        assert_eq!(o.status.code(), Some(2));
        assert!(stderr(&o).starts_with("ndelta: --limit takes NAME=VALUE, not 'index-bits' (names: suffix-array-max, "), "{}", stderr(&o));
    }

    #[test]
    fn completions_come_from_the_same_table() {
        for shell in ["bash", "zsh", "fish"] {
            let o = ndelta(&["completions", shell]);
            ok(&o);
            let script = stdout(&o);
            assert!(script.contains("encode") && script.contains("max-output") && script.contains("max-memory"), "{shell}: {script}");
            if shell == "fish" {
                assert!(script.contains("-s 0") && script.contains("-s 6"), "{shell}: {script}");
            } else {
                assert!(script.contains("-0") && script.contains("-6"), "{shell}: {script}");
            }
            if shell == "zsh" {
                assert!(!script.contains("--threads[") || !script.contains("--threads[use up to N threads]:n:_files"), "{shell}: {script}");
                assert!(script.contains("--color[") && script.contains("(always never auto)"), "{shell}: {script}");
            }
        }
    }

    #[test]
    fn missing_inputs_say_which_and_why() {
        let dir = scratch("missing");
        let (base, _, delta) = pair(&dir);
        let none = dir.join("none");
        for (args, message) in [
            (vec!["decode", p(&none), p(&delta), "-o", p(&dir.join("x"))], format!("ndelta: cannot read BASE '{}': no such file\n", none.display())),
            (vec!["decode", p(&base), p(&none), "-o", p(&dir.join("x"))], format!("ndelta: cannot read DELTA '{}': no such file\n", none.display())),
            (vec!["encode", p(&base), p(&none), "-o", p(&dir.join("x"))], format!("ndelta: cannot read NEW '{}': no such file\n", none.display())),
            (vec!["encode", p(&dir), p(&base), "-o", p(&dir.join("x"))], format!("ndelta: cannot read BASE '{}': is a directory\n", dir.display())),
        ] {
            let o = ndelta(&args);
            assert_eq!(o.status.code(), Some(1), "{args:?}");
            assert_eq!(stderr(&o), message);
            assert!(!dir.join("x").exists());
        }
    }
}

mod safety {
    use super::*;

    #[test]
    fn an_output_that_is_the_base_is_safe() {
        let dir = scratch("output-is-base");
        let (base, new, delta) = pair(&dir);
        // An existing file (here the base itself) is replaced only with -f outside a terminal.
        let before = fs::read(&base).unwrap();
        let o = ndelta(&["decode", p(&base), p(&delta), "-o", p(&base)]);
        assert_eq!(o.status.code(), Some(1));
        assert_eq!(stderr(&o), format!("ndelta: '{}' already exists (pass -f to overwrite)\n", base.display()));
        assert_eq!(fs::read(&base).unwrap(), before);
        let o = ndelta(&["decode", "-f", p(&base), p(&delta), "-o", p(&base)]);
        ok(&o);
        assert_eq!(fs::read(&base).unwrap(), fs::read(&new).unwrap(), "the base is replaced by NEW only once it is whole");
        // Encoding over the new file, too.
        let (base, new, _) = pair(&scratch("output-is-new"));
        let expected = ndelta::encode(&fs::read(&base).unwrap()[..], &fs::read(&new).unwrap());
        ok(&ndelta(&["encode", "--force", p(&base), p(&new), "-o", p(&new)]));
        assert_eq!(fs::read(&new).unwrap(), expected);
    }

    /// A delta encoded with `--check` and decoded against another base that its structure lets
    /// through (one changed region) fails its check: exit 1, nothing written, the delta read
    /// from a file or stdin; `info` says it is checked.
    #[test]
    fn a_check_mismatch_leaves_no_file() {
        let dir = scratch("check-mismatch");
        let (base, new, delta) = pair(&dir);
        ok(&ndelta(&["encode", "-qf", "--check", p(&base), p(&new), "-o", p(&delta)]));
        let o = ndelta(&["info", p(&base), p(&delta)]);
        assert!(stdout(&o).contains("\ncheck     yes"), "{}", stdout(&o));
        let o = ndelta(&["info", "--json", p(&base), p(&delta)]);
        assert!(stdout(&o).contains("\"checked\":true"), "{}", stdout(&o));
        let mut other = fs::read(&base).unwrap();
        other[100] ^= 1;
        let other_base = dir.join("other");
        fs::write(&other_base, &other).unwrap();
        let out = dir.join("out");
        for (args, stdin) in [(vec!["decode", p(&other_base), p(&delta), "-o", p(&out)], Vec::new()), (vec!["decode", p(&other_base), "-", "-o", p(&out)], fs::read(&delta).unwrap())] {
            let o = run(&args, &stdin);
            assert_eq!(o.status.code(), Some(1), "{args:?}");
            assert!(stderr(&o).contains("failed integrity check"), "{}", stderr(&o));
            assert!(stderr(&o).contains("no output file was written"), "{}", stderr(&o));
            assert!(!out.exists(), "no output file");
        }
        // To stdout the data is written as it comes: the message says so.
        let o = ndelta(&["decode", p(&other_base), p(&delta), "-o", "-"]);
        assert_eq!(o.status.code(), Some(1));
        assert!(stderr(&o).contains("bytes already written to stdout are invalid"), "{}", stderr(&o));
        ok(&ndelta(&["decode", p(&base), p(&delta), "-o", p(&out)]));
    }

    #[test]
    fn a_failed_decode_leaves_no_file_and_the_old_one_as_it_was() {
        let dir = scratch("failed-decode");
        let (base, _, delta) = pair(&dir);
        let mut bytes = fs::read(&delta).unwrap();
        bytes.truncate(bytes.len() / 2);
        let cut = dir.join("cut");
        fs::write(&cut, &bytes).unwrap();
        let out = dir.join("out");
        let o = ndelta(&["decode", p(&base), p(&cut), "-o", p(&out)]);
        assert_eq!(o.status.code(), Some(1));
        assert_eq!(stdout(&o), "");
        assert!(stderr(&o).contains("encoded from a different base"), "{}", stderr(&o));
        assert!(!out.exists(), "no output file");
        fs::write(&out, b"kept").unwrap();
        assert_eq!(ndelta(&["decode", "-f", p(&base), p(&cut), "-o", p(&out)]).status.code(), Some(1));
        assert_eq!(fs::read(&out).unwrap(), b"kept");
        let left: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n.to_string_lossy().starts_with(".ndelta-")).collect();
        assert!(left.is_empty(), "temporary files left: {left:?}");
    }

    #[test]
    fn a_closed_stdout_is_a_quiet_success() {
        let dir = scratch("broken-pipe");
        let base = dir.join("base");
        let big = text(3, 200_000);
        fs::write(&base, &big).unwrap();
        let mut new = big.clone();
        new.extend_from_slice(b"one more line\n");
        let delta = dir.join("delta");
        fs::write(&delta, ndelta::encode(&big[..], &new)).unwrap();
        let mut child = command().args(["decode", p(&base), p(&delta)]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut first = [0u8; 10];
        child.stdout.as_mut().unwrap().read_exact(&mut first).unwrap();
        drop(child.stdout.take());
        let o = child.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));
        assert_eq!(stderr(&o), "");
    }

    #[cfg(unix)]
    #[test]
    fn paths_need_not_be_utf8() {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        const EILSEQ: i32 = 92;
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        const EILSEQ: i32 = 84;
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let dir = scratch("not-utf8");
        let (base, new, _) = pair(&dir);
        let odd = dir.join(OsStr::from_bytes(b"new \xff"));
        // Some file systems refuse names that are not UTF-8 (macOS's APFS: EILSEQ): there no
        // such path can reach the tool, so there is nothing to test.
        match fs::copy(&new, &odd) {
            Err(e) if e.raw_os_error() == Some(EILSEQ) => {
                eprintln!("skipped: this file system refuses names that are not UTF-8");
                return;
            }
            r => {
                r.unwrap();
            }
        }
        let delta = dir.join(OsStr::from_bytes(b"delta \xfe"));
        let out = dir.join(OsStr::from_bytes(b"out \xfd"));
        ok(&ndelta(&[OsStr::new("encode"), base.as_os_str(), odd.as_os_str(), OsStr::new("-o"), delta.as_os_str()]));
        ok(&ndelta(&[OsStr::new("decode"), base.as_os_str(), delta.as_os_str(), OsStr::new("-o"), out.as_os_str()]));
        assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
        // `--list=<non-utf8>` (inline `=` form) must keep raw bytes instead of turning into a positional path.
        let list = dir.join(OsStr::from_bytes(b"list \xfc"));
        let out2 = dir.join(OsStr::from_bytes(b"out2 \xfb"));
        let mut line = Vec::new();
        line.extend_from_slice(base.as_os_str().as_bytes());
        line.push(b'\t');
        line.extend_from_slice(out2.as_os_str().as_bytes());
        line.push(b'\t');
        line.extend_from_slice(delta.as_os_str().as_bytes());
        line.push(b'\n');
        fs::write(&list, &line).unwrap();
        let mut list_arg = b"--list=".to_vec();
        list_arg.extend_from_slice(list.as_os_str().as_bytes());
        ok(&ndelta(&[OsStr::new("decode"), OsStr::from_bytes(&list_arg)]));
        assert_eq!(fs::read(&out2).unwrap(), fs::read(&new).unwrap());
    }

    #[test]
    fn a_failed_encode_or_decode_writes_nothing_to_a_named_output() {
        let dir = scratch("nothing-written");
        let (base, _, _) = pair(&dir);
        let garbage = dir.join("garbage");
        fs::write(&garbage, b"\x00\x01\x02 not a delta").unwrap();
        let out = dir.join("out");
        let o = ndelta(&["decode", p(&base), p(&garbage), "-o", p(&out)]);
        assert_eq!(o.status.code(), Some(1));
        assert!(!out.exists());
    }
}

mod streams {
    use super::*;

    #[test]
    fn encode_and_decode_through_files_stdin_and_stdout() {
        let dir = scratch("streams");
        let (base, new, delta) = pair(&dir);
        let out = dir.join("out");
        // Files; no summary where stderr is not a terminal.
        let d1 = dir.join("d1");
        ok(&ndelta(&["encode", p(&base), p(&new), "-o", p(&d1)]));
        assert_eq!(fs::read(&d1).unwrap(), fs::read(&delta).unwrap());
        ok(&ndelta(&["decode", p(&base), p(&d1), "-o", p(&out)]));
        assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
        // NEW and DELTA from stdin, output to stdout (default and -o -).
        let o = run(&["encode", p(&base), "-"], &fs::read(&new).unwrap());
        ok(&o);
        assert_eq!(o.stdout, fs::read(&delta).unwrap());
        for args in [&["decode", p(&base), "-"][..], &["decode", p(&base), "-", "-o", "-"]] {
            let o = run(args, &fs::read(&delta).unwrap());
            ok(&o);
            assert_eq!(o.stdout, fs::read(&new).unwrap());
        }
        // `--` ends the options: a path that starts with -.
        let dashed = dir.join("-d1");
        fs::copy(&delta, &dashed).unwrap();
        ok(&ndelta(&["decode", "-f", "-o", p(&out), p(&base), "--", p(&dashed)]));
        assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
        // --flag=value.
        ok(&ndelta(&["decode", "-f", "--threads=2", "--max-output=1M", "--max-memory=1M", p(&base), p(&delta), "-o", p(&out)]));
        // --stream needs NEW as a file.
        let o = ndelta(&["encode", "--stream", p(&base), "-"]);
        assert_eq!(o.status.code(), Some(2));
    }

    #[test]
    fn the_summary_line_is_shown_with_v_and_never_with_q() {
        let dir = scratch("summary");
        let (base, new, delta) = pair(&dir);
        let o = ndelta(&["encode", "-v", p(&base), p(&new), "-o", p(&dir.join("d"))]);
        assert_eq!(o.status.code(), Some(0));
        let line = stderr(&o);
        assert!(line.starts_with(&format!("wrote {}: ", dir.join("d").display())) && line.contains("% of ") && line.contains(") in ") && line.lines().count() == 1, "{line}");
        let o = ndelta(&["decode", "-v", p(&base), p(&delta), "-o", p(&dir.join("o"))]);
        let line = stderr(&o);
        assert!(line.starts_with(&format!("wrote {}: ", dir.join("o").display())) && line.contains(" from ") && line.contains(" delta in "), "{line}");
        // Checked delta decode summary reports ", check ok".
        let checked = dir.join("checked.nd");
        ok(&ndelta(&["encode", "-q", "--check", p(&base), p(&new), "-o", p(&checked)]));
        let o = ndelta(&["decode", "-vf", p(&base), p(&checked), "-o", p(&dir.join("o"))]);
        assert_eq!(o.status.code(), Some(0));
        assert!(stderr(&o).contains(", check ok"), "{}", stderr(&o));
        ok(&ndelta(&["encode", "-v", "-q", "-f", p(&base), p(&new), "-o", p(&dir.join("d"))]));
        ok(&ndelta(&["decode", "-qf", p(&base), p(&delta), "-o", p(&dir.join("o"))]));
    }

    #[test]
    fn an_output_over_the_limit_names_both_sizes() {
        let dir = scratch("limit");
        let (base, new, delta) = pair(&dir);
        let o = ndelta(&["decode", "--max-output", "1K", p(&base), p(&delta), "-o", p(&dir.join("o"))]);
        assert_eq!(o.status.code(), Some(1));
        let n = thousands(fs::metadata(&new).unwrap().len());
        let err = stderr(&o);
        assert!(err.contains(&format!("({n} bytes)")) && err.contains("--max-output 1.0 KiB (1,024 bytes)"), "{err}");
        assert!(!dir.join("o").exists());
    }

    #[test]
    fn max_memory_bounds_container_decode_and_list() {
        let dir = scratch("max-memory");
        let mut base_plain = Vec::new();
        for i in 0..80u32 {
            base_plain.extend_from_slice(format!("entry-{i:04}: status=ok seq={}\n", i.wrapping_mul(2_654_435_761)).as_bytes());
        }
        let mut new_plain = base_plain.clone();
        new_plain[10] = b'X';
        new_plain.resize(new_plain.len() + (128 << 10), 0);
        let base_bytes = gzip_member(&base_plain);
        let new_bytes = gzip_member(&new_plain);
        assert!(new_plain.len() > new_bytes.len() * 40, "expected high-ratio gzip: {} vs {}", new_plain.len(), new_bytes.len());
        let delta_bytes = ndelta::encode_with(&base_bytes, &new_bytes, ndelta::Options::level(3));
        assert_eq!(delta_bytes[0], 0x40, "expected container delta");

        let (base, delta, out) = (dir.join("base.gz"), dir.join("delta"), dir.join("out.gz"));
        fs::write(&base, &base_bytes).unwrap();
        fs::write(&delta, &delta_bytes).unwrap();

        // Exact --max-output with default (unlimited) --max-memory decodes cleanly.
        let exact = new_bytes.len().to_string();
        ok(&ndelta(&["decode", "--max-output", &exact, p(&base), p(&delta), "-o", p(&out)]));
        assert_eq!(fs::read(&out).unwrap(), new_bytes);
        fs::remove_file(&out).unwrap();

        // Small --max-memory rejects with exit 1, names --max-memory, and writes no output file.
        let o = ndelta(&["decode", "--max-output", &exact, "--max-memory", "1K", p(&base), p(&delta), "-o", p(&out)]);
        assert_eq!(o.status.code(), Some(1));
        let err = stderr(&o);
        assert!(err.contains("--max-memory 1.0 KiB (1,024 bytes)"), "{err}");
        assert!(!out.exists());

        // Sufficient --max-memory decodes cleanly.
        ok(&ndelta(&["decode", "--max-output", &exact, "--max-memory", "256K", p(&base), p(&delta), "-o", p(&out)]));
        assert_eq!(fs::read(&out).unwrap(), new_bytes);
        fs::remove_file(&out).unwrap();

        // Stdin streaming decode (`decode BASE -`) forwards --max-memory.
        let o = run(&["decode", "--max-output", &exact, "--max-memory", "1K", p(&base), "-", "-o", p(&out)], &delta_bytes);
        assert_eq!(o.status.code(), Some(1), "stderr: {}", stderr(&o));
        assert!(stderr(&o).contains("--max-memory 1.0 KiB (1,024 bytes)"), "{}", stderr(&o));
        assert!(!out.exists());
        ok(&run(&["decode", "--max-output", &exact, "--max-memory", "256K", p(&base), "-", "-o", p(&out)], &delta_bytes));
        assert_eq!(fs::read(&out).unwrap(), new_bytes);
        fs::remove_file(&out).unwrap();

        // --list forwards --max-memory to each worker's DecodeOptions.
        let list_out = dir.join("list.gz");
        let list = dir.join("list.tsv");
        fs::write(&list, format!("{}\t{}\t{}\n", base.display(), list_out.display(), delta.display())).unwrap();
        let o = ndelta(&["decode", "--max-memory", "1K", "--list", p(&list)]);
        assert_eq!(o.status.code(), Some(1));
        assert!(stderr(&o).contains("--max-memory 1.0 KiB (1,024 bytes)"), "{}", stderr(&o));
        assert!(!list_out.exists());
        ok(&ndelta(&["decode", "--max-memory", "256K", "--list", p(&list)]));
        assert_eq!(fs::read(&list_out).unwrap(), new_bytes);

        // History decode (`decode BASE -d ...`) and history `info` forward --max-memory.
        let v2_bytes = gzip_member(&[&new_plain[..], b"tail"].concat());
        let d2_bytes = ndelta::encode_with(&[ndelta::Version::Data(&base_bytes), ndelta::Version::Data(&new_bytes)][..], &v2_bytes, ndelta::Options::level(3)).unwrap();
        let d2 = dir.join("d2");
        fs::write(&d2, &d2_bytes).unwrap();
        let o = ndelta(&["decode", "--max-memory", "1K", p(&base), "-d", p(&delta), p(&d2), "-o", p(&out)]);
        assert_eq!(o.status.code(), Some(1), "stderr: {}", stderr(&o));
        assert!(stderr(&o).contains("--max-memory 1.0 KiB (1,024 bytes)"), "{}", stderr(&o));
        assert!(!out.exists());
        // d2's container scans version 1, which -d rebuilt: its streams are taken from the budget.
        ok(&ndelta(&["decode", "--max-memory", "1M", p(&base), "-d", p(&delta), p(&d2), "-o", p(&out)]));
        assert_eq!(fs::read(&out).unwrap(), v2_bytes);
        fs::remove_file(&out).unwrap();
        let o = ndelta(&["info", "--decode", "--max-memory", "1K", p(&base), "-d", p(&delta), p(&d2)]);
        assert_eq!(o.status.code(), Some(1), "stderr: {}", stderr(&o));
        assert!(stderr(&o).contains("--max-memory 1.0 KiB (1,024 bytes)"), "{}", stderr(&o));
        ok(&ndelta(&["info", "--decode", "--max-memory", "1M", p(&base), "-d", p(&delta), p(&d2)]));
    }

    #[test]
    fn layer_switches_keep_working() {
        let dir = scratch("switches");
        let (base, new, _) = pair(&dir);
        let d = dir.join("d");
        for switch in ["--no-containers", "--no-xz", "--no-zstd", "--no-jvm", "--no-corrections", "--no-cm", "--no-fonts", "--no-base64", "--no-words", "--xz-high", "--zstd-high", "--stream"] {
            ok(&ndelta(&["encode", "-qf", switch, p(&base), p(&new), "-o", p(&d)]));
            assert_eq!(ndelta::decode(&fs::read(&base).unwrap()[..], &fs::read(&d).unwrap()).unwrap(), fs::read(&new).unwrap(), "{switch}");
        }
        for level in ["-0", "-1", "-2", "-3", "-4", "-5", "-6"] {
            ok(&ndelta(&["encode", "-f", level, p(&base), p(&new), "-o", p(&d)]));
            let expected = ndelta::encode_with(&fs::read(&base).unwrap()[..], &fs::read(&new).unwrap(), ndelta::Options::level(level[1..].parse().unwrap()));
            assert_eq!(fs::read(&d).unwrap(), expected, "{level}");
        }
        ok(&ndelta(&["encode", "-f", "--level", "5", p(&base), p(&new), "-o", p(&d)]));
        ok(&ndelta(&["encode", "-f", "--level=5", p(&base), p(&new), "-o", p(&d)]));
    }

    /// The switches and limits added for any level are the library's options: the same delta.
    #[test]
    fn switches_and_limits_are_the_options_of_the_library() {
        let dir = scratch("limits");
        let (base, new, _) = pair(&dir);
        let d = dir.join("d");
        let (b, n) = (fs::read(&base).unwrap(), fs::read(&new).unwrap());
        let level = |l: u8| ndelta::Options::level(l);
        let limits = ndelta::Limits::new();
        let cases: Vec<(Vec<&str>, ndelta::Options)> = vec![
            (vec!["--limit", "index-bits=16"], level(3).limits(limits.index_bits(16))),
            (vec!["-5", "--limit", "random-parse-max=none", "--limit", "one-stream-max=1M"], level(5).limits(limits.random_parse_max(None).one_stream_max(Some(1 << 20)))),
            (vec!["--limit", "xz-memory=1T", "--limit", "base64-share=none"], level(3).limits(limits.xz_memory(Some(usize::try_from(1u64 << 40).unwrap_or(usize::MAX))).base64_share(None))),
            (vec!["-6", "--limit", "suffix-array-max=512M"], level(6).limits(limits.suffix_array_max(512 << 20))),
            (vec!["--words"], level(3).words(true)),
            (vec!["-1", "--zstd-after"], level(1).zstd_after(true)),
            (vec!["--big-streams"], level(3).big_streams(true)),
            (vec!["--max-slowdown", "none"], level(3).max_slowdown(None)),
            (vec!["-5", "--max-slowdown", "200"], level(5).max_slowdown(Some(200))),
            (vec!["-6", "--no-xz-high", "--no-zstd-high"], level(6).xz_high(false).zstd_high(false)),
            (vec!["-3", "--xz-high", "--no-xz-high"], level(3).xz_high(false)),
        ];
        for (args, options) in cases {
            ok(&ndelta(&[&["encode", "-qf"], &args[..], &[p(&base), p(&new), "-o", p(&d)]].concat()));
            assert_eq!(fs::read(&d).unwrap(), ndelta::encode_with(&b[..], &n, options), "{args:?}");
        }
        // The T suffix, on decode too.
        ok(&ndelta(&["decode", "-qf", "--max-output", "1T", p(&base), p(&d), "-o", p(&dir.join("back"))]));
        assert_eq!(fs::read(dir.join("back")).unwrap(), n);
    }

    #[test]
    fn xz_high_expands_xz_streams_at_levels_4_and_5() {
        let dir = scratch("xz-high");
        let old = text(3, 4000);
        let mut changed = old.clone();
        changed.splice(9000..9000, text(4, 30));
        let params = ndelta_xz::Params { level: 6, extreme: false, check: 4, block_size: 0 };
        let (b, n) = (ndelta_xz::encode(&old, params).unwrap(), ndelta_xz::encode(&changed, params).unwrap());
        let (base, new, d) = (dir.join("base.xz"), dir.join("new.xz"), dir.join("d"));
        fs::write(&base, &b).unwrap();
        fs::write(&new, &n).unwrap();
        let size = |args: &[&str]| {
            ok(&ndelta(&[&["encode", "-qf"], args, &[p(&base), p(&new), "-o", p(&d)]].concat()));
            let delta = fs::read(&d).unwrap();
            assert_eq!(ndelta::decode(&b[..], &delta).unwrap(), n, "{args:?}");
            delta
        };
        let six = size(&["-6"]);
        assert!(size(&["-6", "--no-xz-high"]).len() > 5 * six.len());
        for level in ["-3", "-4", "-5"] {
            // Without the flag the stream stays compressed: a delta of its bytes, many times larger.
            let plain = size(&[level]);
            assert_eq!(plain, ndelta::encode_with(&b[..], &n, ndelta::Options::level(level[1..].parse().unwrap())), "{level}");
            let high = size(&[level, "--xz-high"]);
            assert_eq!(high, ndelta::encode_with(&b[..], &n, ndelta::Options::level(level[1..].parse().unwrap()).xz_high(true)), "{level}");
            assert!(plain.len() > 5 * high.len() && plain.len() > 5 * six.len(), "{level}: {} {} {}", plain.len(), high.len(), six.len());
        }
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
            }
        }
        !crc
    }

    fn gzip_member(plain: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
        out.extend(ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()));
        out.extend_from_slice(&crc32(plain).to_le_bytes());
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        out
    }

    fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = out.len() as u32;
            let crc = crc32(data);
            let len = data.len() as u32;
            let nlen = name.len() as u16;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&nlen.to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&nlen.to_le_bytes());
            central.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_start = out.len() as u32;
        let cd_size = central.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_start.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    fn prose(seed: u64, sentences: usize) -> Vec<u8> {
        let syllables = ["ka", "lo", "mi", "ren", "dor", "sa", "vel", "tum", "ri", "on", "pa", "ste", "gu", "lin", "ar", "be"];
        let words: Vec<String> = (0..400).map(|k| (0..2 + k % 2).map(|j| syllables[(k * 7 + j * 5 + k / 16) % syllables.len()]).collect()).collect();
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            state >> 33
        };
        let mut out = Vec::new();
        for s in 0..sentences {
            let count = 5 + next() as usize % 10;
            for w in 0..count {
                let r = next() as usize % 400;
                let word = &words[r * r / 400];
                if w == 0 {
                    out.extend_from_slice(word[..1].to_uppercase().as_bytes());
                    out.extend_from_slice(&word.as_bytes()[1..]);
                } else {
                    out.push(b' ');
                    out.extend_from_slice(word.as_bytes());
                }
            }
            out.extend_from_slice(if s % 4 == 3 { b".\n" } else { b". " });
        }
        out
    }

    fn synthetic_font(glyph_count: usize, insert_at: Option<(usize, usize)>) -> Vec<u8> {
        let make_glyph = |mut seed: u64| -> Vec<u8> {
            let mut next = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed
            };
            let n = 10 + (next() % 18) as usize;
            let (mut xs, mut ys) = (Vec::with_capacity(n), Vec::with_capacity(n));
            let (mut x, mut y, mut x_min, mut y_min, mut x_max, mut y_max) = (0i32, 0i32, i32::MAX, i32::MAX, i32::MIN, i32::MIN);
            for _ in 0..n {
                let dx = 1 + (next() % 200) as u8;
                let dy = 1 + (next() % 200) as u8;
                xs.push(dx);
                ys.push(dy);
                x += i32::from(dx);
                y += i32::from(dy);
                x_min = x_min.min(x);
                y_min = y_min.min(y);
                x_max = x_max.max(x);
                y_max = y_max.max(y);
            }
            let mut g = Vec::new();
            g.extend_from_slice(&1i16.to_be_bytes());
            for b in [x_min, y_min, x_max, y_max] {
                g.extend_from_slice(&(b as i16).to_be_bytes());
            }
            g.extend_from_slice(&((n - 1) as u16).to_be_bytes());
            g.extend_from_slice(&0u16.to_be_bytes());
            // Repeat-encoded flag 0x37 (on-curve, positive 1-byte dx and dy).
            g.extend_from_slice(&[0x37 | 8, (n - 1) as u8]);
            g.extend_from_slice(&xs);
            g.extend_from_slice(&ys);
            g
        };
        let mut glyphs: Vec<Vec<u8>> = (0..glyph_count).map(|k| make_glyph(0x9e37_79b9 + k as u64)).collect();
        if let Some((at, extra)) = insert_at {
            let added: Vec<Vec<u8>> = (0..extra).map(|k| make_glyph(0x517c_c1b7 + k as u64)).collect();
            glyphs.splice(at..at, added);
        }
        let mut glyf = Vec::new();
        let mut offsets = vec![0usize];
        for g in &glyphs {
            glyf.extend_from_slice(g);
            if glyf.len() % 2 == 1 {
                glyf.push(0);
            }
            offsets.push(glyf.len());
        }
        let mut loca = Vec::new();
        for o in offsets {
            loca.extend_from_slice(&((o / 2) as u16).to_be_bytes());
        }
        let head = vec![0u8; 54];
        let tables: [(&[u8; 4], &Vec<u8>); 3] = [(b"glyf", &glyf), (b"head", &head), (b"loca", &loca)];
        let mut out = vec![0, 1, 0, 0, 0, 3, 0, 32, 0, 1, 0, 16];
        let mut at = 12 + 16 * tables.len();
        for (tag, t) in tables {
            out.extend_from_slice(&tag[..]);
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&(at as u32).to_be_bytes());
            out.extend_from_slice(&(t.len() as u32).to_be_bytes());
            at += t.len().next_multiple_of(4);
        }
        for (_, t) in tables {
            out.extend_from_slice(t);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        out
    }

    #[test]
    fn no_containers_leaves_gzip_streams_compressed() {
        let dir = scratch("no-containers");
        let old = text(5, 3000);
        let mut changed = old.clone();
        changed.splice(8000..8000, text(6, 30));
        let (b, n) = (gzip_member(&old), gzip_member(&changed));
        let (base, new, d_on, d_off) = (dir.join("base.gz"), dir.join("new.gz"), dir.join("on"), dir.join("off"));
        fs::write(&base, &b).unwrap();
        fs::write(&new, &n).unwrap();
        ok(&ndelta(&["encode", "-q", "-3", p(&base), p(&new), "-o", p(&d_on)]));
        ok(&ndelta(&["encode", "-q", "-3", "--no-containers", p(&base), p(&new), "-o", p(&d_off)]));
        let (on, off) = (fs::read(&d_on).unwrap(), fs::read(&d_off).unwrap());
        assert_eq!(on, ndelta::encode_with(&b[..], &n, ndelta::Options::level(3)));
        assert_eq!(off, ndelta::encode_with(&b[..], &n, ndelta::Options::level(3).containers(false)));
        assert_ne!(on, off);
        assert!(off.len() > 3 * on.len(), "expected --no-containers to leave gzip compressed: {} vs {}", on.len(), off.len());
        assert!(stdout(&ndelta(&["info", p(&base), p(&d_on)])).contains("containers"));
        assert!(!stdout(&ndelta(&["info", p(&base), p(&d_off)])).contains("containers"));
    }

    #[test]
    fn no_words_suppresses_word_layer_on_prose() {
        let dir = scratch("no-words");
        let b = prose(61, 400);
        let mut n = b.clone();
        n.extend_from_slice(&prose(62, 120));
        let (base, new, d_on, d_off) = (dir.join("base.txt"), dir.join("new.txt"), dir.join("on"), dir.join("off"));
        fs::write(&base, &b).unwrap();
        fs::write(&new, &n).unwrap();
        ok(&ndelta(&["encode", "-q", "-5", p(&base), p(&new), "-o", p(&d_on)]));
        ok(&ndelta(&["encode", "-q", "-5", "--no-words", p(&base), p(&new), "-o", p(&d_off)]));
        let (on, off) = (fs::read(&d_on).unwrap(), fs::read(&d_off).unwrap());
        assert_eq!(on, ndelta::encode_with(&b[..], &n, ndelta::Options::level(5)));
        assert_eq!(off, ndelta::encode_with(&b[..], &n, ndelta::Options::level(5).words(false)));
        assert_ne!(on, off);
        assert!(stdout(&ndelta(&["info", p(&base), p(&d_on)])).contains("words"));
        assert!(!stdout(&ndelta(&["info", p(&base), p(&d_off)])).contains("words"));
    }

    #[test]
    fn no_fonts_and_max_slowdown_change_font_deltas() {
        let dir = scratch("fonts-slowdown");
        let b = synthetic_font(500, None);
        let n = synthetic_font(500, Some((250, 30)));
        let (base, new, d_on, d_off) = (dir.join("base.ttf"), dir.join("new.ttf"), dir.join("on"), dir.join("off"));
        fs::write(&base, &b).unwrap();
        fs::write(&new, &n).unwrap();
        // CLI-03: --no-fonts suppresses the font layer at -5.
        ok(&ndelta(&["encode", "-q", "-5", p(&base), p(&new), "-o", p(&d_on)]));
        ok(&ndelta(&["encode", "-q", "-5", "--no-fonts", p(&base), p(&new), "-o", p(&d_off)]));
        let (on, off) = (fs::read(&d_on).unwrap(), fs::read(&d_off).unwrap());
        assert_eq!(on, ndelta::encode_with(&b[..], &n, ndelta::Options::level(5)));
        assert_eq!(off, ndelta::encode_with(&b[..], &n, ndelta::Options::level(5).fonts(false)));
        assert_ne!(on, off);
        assert!(stdout(&ndelta(&["info", p(&base), p(&d_on)])).contains("fonts"));
        assert!(!stdout(&ndelta(&["info", p(&base), p(&d_off)])).contains("fonts"));
        // CLI-06: --max-slowdown 100 vs none changes whether -6 takes the slower CM/words coding on prose.
        let (pb, pn) = (dir.join("pbase.txt"), dir.join("pnew.txt"));
        let pbase = prose(61, 400);
        let mut pnew = pbase.clone();
        pnew.extend_from_slice(&prose(62, 120));
        fs::write(&pb, &pbase).unwrap();
        fs::write(&pn, &pnew).unwrap();
        let (d_cap, d_none) = (dir.join("cap"), dir.join("none"));
        ok(&ndelta(&["encode", "-q", "-6", "--max-slowdown", "100", p(&pb), p(&pn), "-o", p(&d_cap)]));
        ok(&ndelta(&["encode", "-q", "-6", "--max-slowdown", "none", p(&pb), p(&pn), "-o", p(&d_none)]));
        let (cap, none) = (fs::read(&d_cap).unwrap(), fs::read(&d_none).unwrap());
        assert_eq!(cap, ndelta::encode_with(&pbase[..], &pnew, ndelta::Options::level(6).max_slowdown(Some(100))));
        assert_eq!(none, ndelta::encode_with(&pbase[..], &pnew, ndelta::Options::level(6).max_slowdown(None)));
        assert_ne!(cap, none, "--max-slowdown must change the chosen coding");
    }

    #[test]
    fn zstd_high_expands_high_zstd_frames() {
        let dir = scratch("zstd-high");
        let old = text(7, 4000);
        let mut changed = old.clone();
        changed.splice(10_000..10_000, text(8, 30));
        let b = ndelta_zstd::compress_stream(&old, 19, ndelta_zstd::Libzstd::V1_5_7).unwrap();
        let n = ndelta_zstd::compress_stream(&changed, 19, ndelta_zstd::Libzstd::V1_5_7).unwrap();
        let (base, new, d) = (dir.join("base.zst"), dir.join("new.zst"), dir.join("d"));
        fs::write(&base, &b).unwrap();
        fs::write(&new, &n).unwrap();
        let encode = |args: &[&str]| {
            ok(&ndelta(&[&["encode", "-qf"], args, &[p(&base), p(&new), "-o", p(&d)]].concat()));
            let delta = fs::read(&d).unwrap();
            assert_eq!(ndelta::decode(&b[..], &delta).unwrap(), n, "{args:?}");
            delta
        };
        let l3 = encode(&["-3"]);
        let l3_high = encode(&["-3", "--zstd-high"]);
        assert_eq!(l3_high, ndelta::encode_with(&b[..], &n, ndelta::Options::level(3).zstd_high(true)));
        assert!(l3.len() > 3 * l3_high.len(), "-3 vs -3 --zstd-high: {} vs {}", l3.len(), l3_high.len());
        let l6 = encode(&["-6"]);
        let l6_no = encode(&["-6", "--no-zstd-high"]);
        assert_eq!(l6_no, ndelta::encode_with(&b[..], &n, ndelta::Options::level(6).zstd_high(false)));
        assert!(l6_no.len() > 3 * l6.len(), "-6 vs -6 --no-zstd-high: {} vs {}", l6.len(), l6_no.len());
    }

    #[test]
    fn big_streams_bypasses_archive_streaming() {
        let dir = scratch("big-streams");
        let mut old_entry = vec![0u8; 1_100_000];
        let mut x = 0x1234_5678_9abc_def0u64;
        for b in &mut old_entry {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x >> 24) as u8;
        }
        let mut new_entry = old_entry.clone();
        new_entry.splice(500_000..500_000, b"archive entry edit in the middle".iter().copied());
        let b = stored_zip(&[("payload.bin", &old_entry)]);
        let n = stored_zip(&[("payload.bin", &new_entry)]);
        let (base, new, d_stream, d_big) = (dir.join("base.zip"), dir.join("new.zip"), dir.join("stream"), dir.join("big"));
        fs::write(&base, &b).unwrap();
        fs::write(&new, &n).unwrap();
        // Level 3 enables archive streaming when archive-stream-from is crossed; --big-streams bypasses it.
        let lim = ["--limit", "archive-stream-from=512K", "--limit", "stream-segment-log=16"];
        ok(&ndelta(&[&["encode", "-q", "-3"], &lim[..], &[p(&base), p(&new), "-o", p(&d_stream)]].concat()));
        ok(&ndelta(&[&["encode", "-q", "-3", "--big-streams"], &lim[..], &[p(&base), p(&new), "-o", p(&d_big)]].concat()));
        let (streamed, big) = (fs::read(&d_stream).unwrap(), fs::read(&d_big).unwrap());
        let limits = ndelta::Limits::new().archive_stream_from(Some(512 << 10)).stream_segment_log(16);
        assert_eq!(streamed, ndelta::encode_with(&b[..], &n, ndelta::Options::level(3).limits(limits)));
        assert_eq!(big, ndelta::encode_with(&b[..], &n, ndelta::Options::level(3).limits(limits).big_streams(true)));
        assert_ne!(streamed, big, "--big-streams must bypass archive streaming");
    }

    #[test]
    fn limit_and_stream_options_reach_the_encoder() {
        let dir = scratch("limit-and-stream");
        // CLI-07: scattered out-of-order copies from a 3 MiB base rely on the hash index, so
        // --limit index-bits=16 (heavy table collisions) produces a different delta than default.
        let mut b = Vec::with_capacity(3 << 20);
        let mut x = 0xfeed_face_cafe_babe_u64;
        while b.len() < (3 << 20) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            b.extend_from_slice(&x.to_le_bytes());
        }
        let mut n = Vec::with_capacity(200_000);
        for i in 0..800usize {
            let at = ((i * 7919) % (b.len() - 256)) & !7;
            n.extend_from_slice(&b[at..at + 200]);
            n.extend_from_slice(&[b'X', (i & 0xff) as u8]);
        }
        let (base, new, d_def, d_lim) = (dir.join("base.bin"), dir.join("new.bin"), dir.join("def"), dir.join("lim"));
        fs::write(&base, &b).unwrap();
        fs::write(&new, &n).unwrap();
        ok(&ndelta(&["encode", "-q", "-1", p(&base), p(&new), "-o", p(&d_def)]));
        ok(&ndelta(&["encode", "-q", "-1", "--limit", "index-bits=16", p(&base), p(&new), "-o", p(&d_lim)]));
        let (def, lim) = (fs::read(&d_def).unwrap(), fs::read(&d_lim).unwrap());
        let lim16 = ndelta::Limits::new().index_bits(16);
        assert_eq!(lim, ndelta::encode_with(&b[..], &n, ndelta::Options::level(1).limits(lim16)));
        assert_ne!(def, lim, "--limit index-bits=16 must change the encoded delta");
        // RB-1 CLI: --stream with explicit small segment/window actually streams and matches encode_stream.
        let (sb, sn) = (&b[..300_000], &b[..300_000]);
        let mut sn = sn.to_vec();
        sn.splice(100_000..100_000, b"streamed edit".iter().copied());
        let (sbase, snew, d_mem, d_str) = (dir.join("sbase"), dir.join("snew"), dir.join("smem"), dir.join("sstr"));
        fs::write(&sbase, sb).unwrap();
        fs::write(&snew, &sn).unwrap();
        ok(&ndelta(&["encode", "-q", "-1", p(&sbase), p(&snew), "-o", p(&d_mem)]));
        ok(&ndelta(&["encode", "-q", "-1", "--stream", "--limit", "stream-segment-log=16", "--limit", "stream-window=1M", p(&sbase), p(&snew), "-o", p(&d_str)]));
        let stream_lim = ndelta::Limits::new().stream_segment_log(16).stream_window(Some(1 << 20));
        let mut expected = Vec::new();
        ndelta::encode_stream(sb, std::io::Cursor::new(&sn), sn.len() as u64, &mut expected, ndelta::Options::level(1).limits(stream_lim)).unwrap();
        let streamed = fs::read(&d_str).unwrap();
        assert_eq!(streamed, expected);
        assert_ne!(streamed, fs::read(&d_mem).unwrap(), "--stream must actually run the streaming encoder");
    }
}

mod info {
    use super::*;

    #[test]
    fn info_names_layers_and_what_a_decoder_needs() {
        let dir = scratch("info");
        let (base, new, delta) = pair(&dir);
        let size = fs::metadata(&new).unwrap().len();
        for (level, extra) in [("-3", None), ("-5", Some("--no-words"))] {
            let mut args = vec!["encode", "-qf", level];
            args.extend(extra);
            args.extend([p(&base), p(&new), "-o", p(&delta)]);
            ok(&ndelta(&args));
            let o = ndelta(&["info", p(&base), p(&delta)]);
            ok(&o);
            let out = stdout(&o);
            assert!(out.contains(&format!("({} bytes)", thousands(size))), "{out}");
            assert!(out.contains("\nformat    "), "{out}");
            assert!(out.contains("\ncheck     none\n"), "{out}");
            assert!(out.contains("requires  base file"), "{out}");
            if extra.is_some() {
                assert!(!out.contains("word dictionary"), "{out}");
            }
        }
    }

    #[test]
    fn info_json_has_a_stable_shape_and_errors_too() {
        let dir = scratch("info-json");
        let (base, new, delta) = pair(&dir);
        let o = ndelta(&["info", "--json", p(&base), p(&delta)]);
        ok(&o);
        let v = json::parse(&stdout(&o)).unwrap();
        assert_eq!(v.get("delta_bytes"), Some(&json::Value::Number(fs::metadata(&delta).unwrap().len() as f64)));
        assert_eq!(v.get("rebuilds_bytes"), Some(&json::Value::Number(fs::metadata(&new).unwrap().len() as f64)));
        assert_eq!(v.get("checked"), Some(&json::Value::Bool(false)));
        assert!(matches!(v.get("layers"), Some(json::Value::Array(l)) if !l.is_empty()));
        assert!(matches!(v.get("features"), Some(json::Value::Array(_))));
        assert_eq!(v.get("versions_needed"), Some(&json::Value::Number(1.0)));
        // Errors are JSON too (on stdout), with the usual status.
        let missing = dir.join("no-such-file");
        let o = ndelta(&["info", "--json", p(&base), p(&missing)]);
        assert_eq!(o.status.code(), Some(1));
        let v = json::parse(&stdout(&o)).unwrap();
        assert!(matches!(v.get("error"), Some(json::Value::String(s)) if s.contains("no such file")), "{}", stdout(&o));
        // Quotes in paths are escaped in the JSON string (Windows rejects '"' as an invalid filename).
        let none = dir.join("no \"such\" file");
        let o = ndelta(&["info", "--json", p(&base), p(&none)]);
        assert_eq!(o.status.code(), Some(1));
        let v = json::parse(&stdout(&o)).unwrap();
        assert!(
            matches!(v.get("error"), Some(json::Value::String(s)) if s.contains("cannot read DELTA") && s.contains("\"such\"") && (!cfg!(unix) || s.contains("no such file"))),
            "{}",
            stdout(&o),
        );
        let o = ndelta(&["info", "--json", "--bogus", p(&base), p(&delta)]);
        assert_eq!(o.status.code(), Some(2));
        let v = json::parse(&stdout(&o)).unwrap();
        assert_eq!(v.get("usage"), Some(&json::Value::Bool(true)));
    }

    #[test]
    fn info_without_base_inspects_delta_alone() {
        let dir = scratch("info-delta-only");
        let (base, new, delta) = pair(&dir);
        // Single-base delta without BASE: reports format & requirements; rebuilds needs BASE.
        let o = ndelta(&["info", p(&delta)]);
        ok(&o);
        let out = stdout(&o);
        assert!(out.contains("rebuilds  unknown (pass BASE to compute)\n"), "{out}");
        assert!(out.contains("requires  base file"), "{out}");

        let o = ndelta(&["info", "--json", p(&delta)]);
        ok(&o);
        let v = json::parse(&stdout(&o)).unwrap();
        assert_eq!(v.get("rebuilds_bytes"), Some(&json::Value::Null));
        assert_eq!(v.get("versions_needed"), Some(&json::Value::Number(1.0)));

        // Shrinking delta (new < base) must not underflow when BASE is omitted.
        let shrink = dir.join("shrink.nd");
        ok(&ndelta(&["encode", "-qf", p(&new), p(&base), "-o", p(&shrink)]));
        let o = ndelta(&["info", p(&shrink)]);
        ok(&o);
        assert!(stdout(&o).contains("rebuilds  unknown (pass BASE to compute)\n"), "{}", stdout(&o));

        // Splice delta without BASE must also inspect cleanly.
        let s1 = dir.join("s1.txt");
        let s2 = dir.join("s2.txt");
        let sd = dir.join("s.nd");
        fs::write(&s1, "hello world\n".repeat(40)).unwrap();
        fs::write(&s2, format!("{}!", "hello world\n".repeat(40))).unwrap();
        ok(&ndelta(&["encode", "-qf", p(&s1), p(&s2), "-o", p(&sd)]));
        let o = ndelta(&["info", p(&sd)]);
        ok(&o);
        assert!(stdout(&o).contains("single splice"), "{}", stdout(&o));

        // History delta without BASE (no /dev/null needed!): reports versions_needed.
        let v3 = dir.join("v3.txt");
        let d2 = dir.join("d2.nd");
        let d3 = dir.join("d3.nd");
        let mut v3_bytes = fs::read(&base).unwrap();
        v3_bytes.extend_from_slice(&fs::read(&new).unwrap());
        fs::write(&v3, &v3_bytes).unwrap();
        ok(&ndelta(&["encode", "-qf", p(&base), p(&new), "-o", p(&d2)]));
        ok(&ndelta(&["encode", "-qf", p(&base), "-d", p(&d2), p(&v3), "-o", p(&d3)]));
        let o = ndelta(&["info", p(&d3)]);
        ok(&o);
        let out = stdout(&o);
        assert!(out.contains("rebuilds  unknown (pass --decode with earlier versions)\n"), "{out}");
        assert!(out.contains("requires  2 earlier versions"), "{out}");

        // `--decode` with only DELTA (no BASE) is a usage error (exit 2).
        let o = ndelta(&["info", "--decode", p(&delta)]);
        assert_eq!(o.status.code(), Some(2), "stderr: {}", stderr(&o));

        // Truncated/corrupt history inner headers must fail (not print exit 0) and not blame a history.
        for (name, bytes) in [
            ("trunc-hist.nd", &[0x08u8, 0x02, 0x00, 0x00][..]),
            ("trunc-zstd-hist.nd", &[0x04, 0x90]),
            ("trunc-checked-hist.nd", &[0xb0, 0x08, 0x02, 0x00, 0x00, 0, 0, 0, 0]),
        ] {
            let bad = dir.join(name);
            fs::write(&bad, bytes).unwrap();
            let o = ndelta(&["info", p(&bad)]);
            assert_eq!(o.status.code(), Some(1), "{name}: stdout={} stderr={}", stdout(&o), stderr(&o));
            assert!(!stderr(&o).contains("different history"), "{name}: {}", stderr(&o));
        }

        // Single-argument stdin `-` works for both text and JSON, and empty stdin fails cleanly.
        let delta_bytes = fs::read(&d3).unwrap();
        let o = run(&["info", "-"], &delta_bytes);
        ok(&o);
        assert!(stdout(&o).contains("requires  2 earlier versions"), "{}", stdout(&o));
        let o = run(&["info", "--json", "-"], &delta_bytes);
        ok(&o);
        let v = json::parse(&stdout(&o)).unwrap();
        assert_eq!(v.get("versions_needed"), Some(&json::Value::Number(2.0)));
        let o = run(&["info", "-"], b"");
        assert_eq!(o.status.code(), Some(1), "stderr: {}", stderr(&o));
        assert!(!stderr(&o).contains("different history"), "{}", stderr(&o));

        // Self-sized container delta reports exact rebuilt size even without BASE.
        let gz1 = dir.join("c1.gz");
        let gz2 = dir.join("c2.gz");
        let gzd = dir.join("c.nd");
        let t1 = "container info test line\n".repeat(120);
        let t2 = format!("{}extra\n", "container info test line\n".repeat(120));
        let gz = |s: &str| {
            let mut c = Command::new("gzip").arg("-n").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().ok()?;
            c.stdin.take()?.write_all(s.as_bytes()).ok()?;
            let out = c.wait_with_output().ok()?;
            out.status.success().then_some(out.stdout)
        };
        if let (Some(b1), Some(b2)) = (gz(&t1), gz(&t2)) {
            fs::write(&gz1, &b1).unwrap();
            fs::write(&gz2, &b2).unwrap();
            ok(&ndelta(&["encode", "-qf", p(&gz1), p(&gz2), "-o", p(&gzd)]));
            let o = ndelta(&["info", p(&gzd)]);
            ok(&o);
            let out = stdout(&o);
            if out.contains("containers") {
                assert!(out.contains(&format!("{} B", b2.len())) || out.contains(&format!("({} bytes)", thousands(b2.len() as u64))), "{out}");
            }
        }

        // Segmented delta reports segment size cleanly without BASE.
        let sb = dir.join("seg-base.txt");
        let sn = dir.join("seg-new.txt");
        let sd2 = dir.join("seg.nd");
        let seg_b = "0123456789abcdef\n".repeat(12_000);
        let mut seg_n = seg_b.clone().into_bytes();
        seg_n[100_000] = b'X';
        fs::write(&sb, &seg_b).unwrap();
        fs::write(&sn, &seg_n).unwrap();
        ok(&ndelta(&["encode", "-qf", "--stream", "--limit", "stream-segment-log=16", p(&sb), p(&sn), "-o", p(&sd2)]));
        let o = ndelta(&["info", p(&sd2)]);
        ok(&o);
        assert!(stdout(&o).contains("64 KiB segments"), "{}", stdout(&o));

        // Two-argument `info BASE DELTA` still opens BASE before DELTA (missing BASE reported first).
        let o = ndelta(&["info", p(&dir.join("missing-base")), p(&dir.join("missing-delta"))]);
        assert_eq!(o.status.code(), Some(1));
        assert!(stderr(&o).contains("cannot read BASE"), "{}", stderr(&o));
    }

    /// A small JSON reader: enough to check that the output parses and has its fields.
    pub(crate) mod json {
        #[derive(Debug, PartialEq)]
        pub(crate) enum Value {
            Null,
            Bool(bool),
            Number(f64),
            String(String),
            Array(Vec<Value>),
            Object(Vec<(String, Value)>),
        }

        impl Value {
            pub(crate) fn get(&self, key: &str) -> Option<&Value> {
                match self {
                    Self::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                    _ => None,
                }
            }
        }

        pub(crate) fn parse(text: &str) -> Option<Value> {
            let mut chars: Vec<char> = text.trim_end().chars().collect();
            chars.reverse();
            let v = value(&mut chars)?;
            chars.is_empty().then_some(v)
        }

        fn skip(c: &mut Vec<char>) {
            while c.last().is_some_and(|x| x.is_whitespace()) {
                c.pop();
            }
        }

        fn value(c: &mut Vec<char>) -> Option<Value> {
            skip(c);
            let v = match *c.last()? {
                '{' => {
                    c.pop();
                    let mut fields = Vec::new();
                    skip(c);
                    if c.last() == Some(&'}') {
                        c.pop();
                        return Some(Value::Object(fields));
                    }
                    loop {
                        skip(c);
                        let Value::String(k) = value(c)? else { return None };
                        skip(c);
                        (c.pop()? == ':').then_some(())?;
                        fields.push((k, value(c)?));
                        skip(c);
                        match c.pop()? {
                            ',' => {}
                            '}' => break Value::Object(fields),
                            _ => return None,
                        }
                    }
                }
                '[' => {
                    c.pop();
                    let mut items = Vec::new();
                    skip(c);
                    if c.last() == Some(&']') {
                        c.pop();
                        return Some(Value::Array(items));
                    }
                    loop {
                        items.push(value(c)?);
                        skip(c);
                        match c.pop()? {
                            ',' => {}
                            ']' => break Value::Array(items),
                            _ => return None,
                        }
                    }
                }
                '"' => {
                    c.pop();
                    let mut s = String::new();
                    loop {
                        match c.pop()? {
                            '"' => break Value::String(s),
                            '\\' => match c.pop()? {
                                'n' => s.push('\n'),
                                't' => s.push('\t'),
                                'r' => s.push('\r'),
                                'u' => {
                                    let hex: String = (0..4).map(|_| c.pop()).collect::<Option<_>>()?;
                                    s.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                                }
                                x @ ('"' | '\\' | '/') => s.push(x),
                                _ => return None,
                            },
                            x if u32::from(x) < 0x20 => return None,
                            x => s.push(x),
                        }
                    }
                }
                't' | 'f' | 'n' => {
                    let mut word = String::new();
                    while c.last().is_some_and(char::is_ascii_alphabetic) {
                        word.push(c.pop()?);
                    }
                    match word.as_str() {
                        "true" => Value::Bool(true),
                        "false" => Value::Bool(false),
                        "null" => Value::Null,
                        _ => return None,
                    }
                }
                _ => {
                    let mut num = String::new();
                    while c.last().is_some_and(|x| x.is_ascii_digit() || matches!(x, '-' | '.' | 'e' | 'E' | '+')) {
                        num.push(c.pop()?);
                    }
                    Value::Number(num.parse().ok()?)
                }
            };
            Some(v)
        }
    }
}

mod history {
    use super::*;

    #[test]
    fn a_history_encodes_decodes_and_says_what_it_needs() {
        let dir = scratch("history");
        let versions: Vec<Vec<u8>> = (0..3).map(|k| {
            let mut v = text(1, 2000);
            for j in 0..k {
                v.splice(1000 * (j + 1)..1000 * (j + 1), text(10 + j as u32, 5));
            }
            v
        }).collect();
        let v: Vec<PathBuf> = (0..3).map(|k| dir.join(format!("v{k}"))).collect();
        for (path, data) in v.iter().zip(&versions) {
            fs::write(path, data).unwrap();
        }
        let (d1, d2, out) = (dir.join("d1"), dir.join("d2"), dir.join("out"));
        ok(&ndelta(&["encode", p(&v[0]), p(&v[1]), "-o", p(&d1)]));
        ok(&ndelta(&["encode", p(&v[0]), "-d", p(&d1), p(&v[2]), "-o", p(&d2)]));
        ok(&ndelta(&["decode", p(&v[0]), "-d", p(&d1), p(&d2), "-o", p(&out)]));
        assert_eq!(fs::read(&out).unwrap(), versions[2]);
        // `info` with a history requires --decode so `info` never decodes unexpectedly.
        let refused = ndelta(&["info", p(&v[0]), "-d", p(&d1), p(&d2)]);
        assert_eq!(refused.status.code(), Some(2), "stderr: {}", stderr(&refused));
        assert!(stderr(&refused).contains("pass --decode"), "{}", stderr(&refused));
        let o = ndelta(&["info", "--decode", p(&v[0]), "-d", p(&d1), p(&d2)]);
        ok(&o);
        let info_out = stdout(&o);
        assert!(
            info_out.contains(&format!("delta     {} B\n", fs::metadata(&d2).unwrap().len()))
                && info_out.contains(&format!("({} bytes)\n", thousands(versions[2].len() as u64))),
            "{info_out}"
        );
        // Header-only `info` with a single base notes unused --max-memory without --decode.
        let note_run = ndelta(&["info", "--max-memory", "1M", p(&v[0]), p(&d1)]);
        assert!(note_run.status.success(), "stderr: {}", stderr(&note_run));
        assert!(stderr(&note_run).contains("--max-memory has no effect on info without --decode"), "{}", stderr(&note_run));
        // `info --decode` also works on a single base.
        ok(&ndelta(&["info", "--decode", p(&v[0]), p(&d1)]));
        let o = ndelta(&["decode", p(&v[0]), p(&d1), "-d", p(&d2)]);
        assert_eq!(o.status.code(), Some(2), "the last path cannot be a -d delta");
        // With a history ending in -d DELTA, --json base_bytes is the rebuilt previous version's length, not the delta's.
        let enc_json = ndelta(&["encode", "-f", "--json", p(&v[0]), "-d", p(&d1), p(&v[2]), "-o", p(&d2)]);
        ok(&enc_json);
        let ev = info::json::parse(&stdout(&enc_json)).unwrap();
        assert_eq!(ev.get("base_bytes"), Some(&info::json::Value::Number(versions[1].len() as f64)), "{}", stdout(&enc_json));
        let dec_json = ndelta(&["decode", "-f", "--json", p(&v[0]), "-d", p(&d1), p(&d2), "-o", p(&out)]);
        ok(&dec_json);
        let dv = info::json::parse(&stdout(&dec_json)).unwrap();
        assert_eq!(dv.get("base_bytes"), Some(&info::json::Value::Number(versions[1].len() as f64)), "{}", stdout(&dec_json));
    }

    #[test]
    fn a_delta_that_needs_earlier_versions_says_so() {
        let dir = scratch("needs-earlier");
        // Two unrelated versions; the new one is both.
        let noise = |seed: u64| -> Vec<u8> {
            let mut x = seed;
            (0..60_000).map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            }).collect()
        };
        let (a, b) = (noise(7), noise(11));
        let mut c = a.clone();
        c.extend_from_slice(&b);
        let history = [ndelta::Version::Data(&a[..]), ndelta::Version::Data(&b[..])];
        let delta = ndelta::encode(&history[..], &c).unwrap();
        let (bp, dp) = (dir.join("b"), dir.join("d"));
        fs::write(&bp, &b).unwrap();
        fs::write(&dp, &delta).unwrap();
        let out = dir.join("o");
        let o = ndelta(&["decode", p(&bp), p(&dp), "-o", p(&out)]);
        assert_eq!(o.status.code(), Some(1));
        let err = stderr(&o);
        assert!(
            err.contains("requires 2 earlier versions") && err.contains(&format!("ndelta decode V1 '{}' '{}' -o '{}'", bp.display(), dp.display(), out.display())),
            "{err}"
        );
        let o = ndelta(&["info", p(&bp), p(&dp)]);
        ok(&o);
        let text_out = stdout(&o);
        assert!(text_out.contains("unknown (pass --decode with earlier versions)") && text_out.contains("format    history, "), "{text_out}");
        let o = ndelta(&["info", "--json", p(&bp), p(&dp)]);
        ok(&o);
        assert!(stdout(&o).contains("\"rebuilds_bytes\":null") && stdout(&o).contains("\"versions_needed\":2"), "{}", stdout(&o));
    }
}

mod history_limits {
    use super::*;

    /// --history-window, --history-bytes and --history-refs: 0 leaves the version 2 back out (the
    /// delta is against the one before), `all` is the default here, other values a usage error.
    #[test]
    fn the_history_limits_are_the_options_of_the_library() {
        let dir = scratch("history-limits");
        let noise = |seed: u64| -> Vec<u8> {
            let mut x = seed;
            (0..60_000).map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            }).collect()
        };
        let (a, b) = (noise(7), noise(11));
        let mut c = a.clone();
        c.extend_from_slice(&b);
        let (ap, bp, cp, out) = (dir.join("a"), dir.join("b"), dir.join("c"), dir.join("d"));
        fs::write(&ap, &a).unwrap();
        fs::write(&bp, &b).unwrap();
        fs::write(&cp, &c).unwrap();
        let history = [ndelta::Version::Data(&a[..]), ndelta::Version::Data(&b[..])];
        let named = ndelta::encode(&history[..], &c).unwrap();
        let alone = ndelta::encode(&b[..], &c);
        assert_ne!(named, alone);
        for (flag, value, expected) in [
            ("--history-window", "0", &alone),
            ("--history-window", "1", &named),
            ("--history-window", "all", &named),
            ("--history-bytes", "0", &alone),
            ("--history-bytes", "1M", &named),
            ("--history-bytes", "all", &named),
            ("--history-refs", "0", &alone),
            ("--history-refs", "all", &named),
        ] {
            ok(&ndelta(&["encode", "-f", flag, value, p(&ap), p(&bp), p(&cp), "-o", p(&out)]));
            assert_eq!(&fs::read(&out).unwrap(), expected, "{flag} {value}");
        }
        for (flag, value) in [("--history-window", "x"), ("--history-bytes", "1Q"), ("--history-refs", "-1")] {
            let o = ndelta(&["encode", "-f", flag, value, p(&ap), p(&bp), p(&cp), "-o", p(&out)]);
            assert_eq!(o.status.code(), Some(2), "{flag} {value}: {}", stderr(&o));
        }
    }
}

mod list {
    use super::*;

    /// Three items (base, delta, output, expected) in `dir`, and the `BASE<TAB>NEW<TAB>DELTA` list naming them.
    fn items(dir: &Path) -> (Vec<[PathBuf; 4]>, String) {
        let mut items = Vec::new();
        let mut list = String::new();
        for k in 0..3 {
            let base: Vec<u8> = (0..4000u32).flat_map(|i| format!("line {i} of file {k}\n").into_bytes()).collect();
            let mut new = base.clone();
            new.splice(1000..1000, format!("an edit in file {k}\n").into_bytes());
            let paths = ["base", "delta", "out", "new"].map(|part| dir.join(format!("{part} {k}")));
            fs::write(&paths[0], &base).unwrap();
            fs::write(&paths[1], ndelta::encode(&base[..], &new)).unwrap();
            fs::write(&paths[3], &new).unwrap();
            list += &[&paths[0], &paths[2], &paths[1]].map(|p| p.display().to_string()).join("\t");
            list.push('\n');
            items.push(paths);
        }
        (items, list)
    }

    fn decoded(item: &[PathBuf; 4]) -> bool {
        fs::read(&item[2]).is_ok_and(|out| out == fs::read(&item[3]).unwrap())
    }

    #[test]
    fn every_item_is_decoded() {
        let dir = scratch("list-every");
        let (items, list) = items(&dir);
        let list_path = dir.join("items");
        fs::write(&list_path, list).unwrap();
        for threads in ["1", "2"] {
            ok(&ndelta(&["decode", "--threads", threads, "--list", p(&list_path)]));
            assert!(items.iter().all(decoded));
            for item in &items {
                fs::remove_file(&item[2]).unwrap();
            }
        }
    }

    #[test]
    fn a_corrupt_delta_fails_alone() {
        let dir = scratch("list-corrupt");
        let (items, list) = items(&dir);
        let mut delta = fs::read(&items[1][1]).unwrap();
        let n = delta.len();
        delta[n / 2..].iter_mut().for_each(|b| *b = !*b);
        fs::write(&items[1][1], delta).unwrap();
        let list_path = dir.join("items");
        fs::write(&list_path, list).unwrap();
        let o = ndelta(&["decode", "--list", p(&list_path)]);
        assert_eq!(o.status.code(), Some(1));
        let err = stderr(&o);
        assert!(err.starts_with(&format!("ndelta: {}:2: cannot apply '{}'", list_path.display(), items[1][1].display())), "{err}");
        assert!(err.ends_with("ndelta: 1 of 3 items failed (2 written; pass -f to overwrite on retry)\n"), "{err}");
        assert!(decoded(&items[0]) && decoded(&items[2]));
        assert!(!items[1][2].exists(), "a failed item's output is not written");
    }

    #[test]
    fn a_missing_base_fails_alone() {
        let dir = scratch("list-missing");
        let (items, list) = items(&dir);
        fs::remove_file(&items[0][0]).unwrap();
        let list_path = dir.join("items");
        fs::write(&list_path, list).unwrap();
        let o = ndelta(&["decode", "--list", p(&list_path)]);
        assert_eq!(o.status.code(), Some(1));
        let err = stderr(&o);
        assert!(err.starts_with(&format!("ndelta: {}:1: {}: no such file\n", list_path.display(), items[0][0].display())), "{err}");
        assert!(!items[0][2].exists() && decoded(&items[1]) && decoded(&items[2]));
    }

    #[test]
    fn the_list_can_come_from_stdin() {
        let dir = scratch("list-stdin");
        let (items, list) = items(&dir);
        ok(&run(&["decode", "--list", "-"], list.as_bytes()));
        assert!(items.iter().all(decoded));
    }

    #[test]
    fn an_item_whose_output_is_its_base_is_safe() {
        let dir = scratch("list-output-is-base");
        let (items, _) = items(&dir);
        let before = fs::read(&items[0][0]).unwrap();
        let list = format!("{}\t{}\t{}\n", items[0][0].display(), items[0][0].display(), items[0][1].display());
        // Without -f, --list refuses to overwrite an existing output and keeps it intact.
        let o = run(&["decode", "--list", "-"], list.as_bytes());
        assert_eq!(o.status.code(), Some(1), "stderr: {}", stderr(&o));
        assert!(stderr(&o).contains("already exists (pass -f to overwrite)"), "{}", stderr(&o));
        assert_eq!(fs::read(&items[0][0]).unwrap(), before);
        // With -f, overwriting the base itself works safely via temp rename.
        ok(&run(&["decode", "-f", "--list", "-"], list.as_bytes()));
        assert_eq!(fs::read(&items[0][0]).unwrap(), fs::read(&items[0][3]).unwrap());
    }

    #[test]
    fn list_json_reports_success_and_failures() {
        use super::info::json;
        let dir = scratch("list-json");
        let (items, list) = items(&dir);
        let list_path = dir.join("items");
        fs::write(&list_path, &list).unwrap();
        // All-pass: exit 0, failed is empty, every output written.
        let o = ndelta(&["decode", "--list", p(&list_path), "--json"]);
        ok(&o);
        let v = json::parse(&stdout(&o)).unwrap();
        assert_eq!(v.get("items"), Some(&json::Value::Number(3.0)));
        assert_eq!(v.get("failed"), Some(&json::Value::Array(Vec::new())));
        assert!(matches!(v.get("seconds"), Some(json::Value::Number(_))));
        assert!(items.iter().all(decoded));
        // Partial failure: corrupt item 2, clear outputs, expect exit 1 and 1-based line number in JSON.
        for item in &items {
            fs::remove_file(&item[2]).unwrap();
        }
        let mut bad = fs::read(&items[1][1]).unwrap();
        let half = bad.len() / 2;
        bad[half..].iter_mut().for_each(|b| *b = !*b);
        fs::write(&items[1][1], bad).unwrap();
        let o = ndelta(&["decode", "--list", p(&list_path), "--json"]);
        assert_eq!(o.status.code(), Some(1), "stderr: {}", stderr(&o));
        assert_eq!(stderr(&o), "");
        let v = json::parse(&stdout(&o)).unwrap();
        assert_eq!(v.get("items"), Some(&json::Value::Number(3.0)));
        let Some(json::Value::Array(failed)) = v.get("failed") else { panic!("no failed array: {}", stdout(&o)) };
        assert_eq!(failed.len(), 1, "{}", stdout(&o));
        assert_eq!(failed[0].get("line"), Some(&json::Value::Number(2.0)));
        assert!(matches!(failed[0].get("error"), Some(json::Value::String(s)) if !s.is_empty()), "{}", stdout(&o));
        assert!(decoded(&items[0]) && decoded(&items[2]) && !items[1][2].exists());
    }

    #[test]
    fn encode_and_decode_share_the_exact_same_list_file() {
        use std::fmt::Write as _;
        let dir = scratch("list-roundtrip");
        let mut list = String::new();
        let mut expected = Vec::new();
        for k in 0..3 {
            let base: Vec<u8> = (0..3000u32).flat_map(|i| format!("line {i} of batch {k}\n").into_bytes()).collect();
            let mut new = base.clone();
            new.splice(800..800, format!("batch edit {k}\n").into_bytes());
            let base_p = dir.join(format!("base {k}"));
            let new_p = dir.join(format!("new {k}"));
            let delta_p = dir.join(format!("delta {k}.nd"));
            fs::write(&base_p, &base).unwrap();
            fs::write(&new_p, &new).unwrap();
            let _ = writeln!(list, "{}\t{}\t{}", base_p.display(), new_p.display(), delta_p.display());
            expected.push((new_p, delta_p, new));
        }
        let list_path = dir.join("items.tsv");
        fs::write(&list_path, &list).unwrap();
        // Encode all deltas from the list (with --check, verified on decode).
        for threads in ["1", "2"] {
            let o = ndelta(&["encode", "-v", "--check", "--threads", threads, "--list", p(&list_path)]);
            assert!(o.status.success(), "stderr: {}", stderr(&o));
            assert!(stderr(&o).contains("encoded 3 items in"), "{}", stderr(&o));
            for (_, delta_p, _) in &expected {
                assert!(delta_p.exists());
            }
            // Re-running without -f refuses to overwrite existing deltas.
            let refused = ndelta(&["encode", "--list", p(&list_path)]);
            assert_eq!(refused.status.code(), Some(1), "stderr: {}", stderr(&refused));
            assert!(stderr(&refused).contains("already exists (pass -f to overwrite)"), "{}", stderr(&refused));
            // Re-running with -f succeeds.
            ok(&ndelta(&["encode", "-f", "--check", "--threads", threads, "--list", p(&list_path)]));
            for (_, delta_p, _) in &expected {
                if threads == "1" {
                    fs::remove_file(delta_p).unwrap();
                }
            }
        }
        // Remove NEW files, then decode using the EXACT same list file without modifying it.
        for (new_p, _, _) in &expected {
            fs::remove_file(new_p).unwrap();
        }
        let o = ndelta(&["decode", "-v", "--list", p(&list_path)]);
        assert!(o.status.success(), "stderr: {}", stderr(&o));
        assert!(stderr(&o).contains("decoded 3 items in"), "{}", stderr(&o));
        for (new_p, _, want) in &expected {
            assert_eq!(fs::read(new_p).unwrap(), *want);
        }
        // Also verify `decode -f --list` overwrites existing NEW files in place using the same list.
        ok(&ndelta(&["decode", "-f", "--list", p(&list_path)]));
        for (new_p, _, want) in &expected {
            assert_eq!(fs::read(new_p).unwrap(), *want);
        }
    }

    #[test]
    fn encode_list_stream_stdin_json_and_partial_failures() {
        use std::fmt::Write as _;
        use super::info::json;
        let dir = scratch("list-encode-features");
        let mut list = String::new();
        let mut expected = Vec::new();
        for k in 0..3 {
            let base: Vec<u8> = (0..2000u32).flat_map(|i| format!("row {i} of file {k}\n").into_bytes()).collect();
            let mut new = base.clone();
            new.splice(500..500, format!("stream edit {k}\n").into_bytes());
            let base_p = dir.join(format!("b{k}"));
            let new_p = dir.join(format!("n{k}"));
            let delta_p = dir.join(format!("d{k}.nd"));
            fs::write(&base_p, &base).unwrap();
            fs::write(&new_p, &new).unwrap();
            let _ = writeln!(list, "{}\t{}\t{}", base_p.display(), new_p.display(), delta_p.display());
            expected.push((base_p, new_p, delta_p, new));
        }
        // --stream + stdin list + --json
        let o = run(&["encode", "-1", "--stream", "--json", "--list", "-"], list.as_bytes());
        ok(&o);
        let v = json::parse(&stdout(&o)).unwrap();
        assert_eq!(v.get("items"), Some(&json::Value::Number(3.0)));
        assert_eq!(v.get("failed"), Some(&json::Value::Array(Vec::new())));
        // Verify streamed deltas decode cleanly with the exact same list via stdin.
        for (_, new_p, _, _) in &expected {
            fs::remove_file(new_p).unwrap();
        }
        ok(&run(&["decode", "--list", "-"], list.as_bytes()));
        for (_, new_p, _, want) in &expected {
            assert_eq!(fs::read(new_p).unwrap(), *want);
        }
        // Partial failure: missing NEW on line 2 + malformed line 4.
        for (_, _, delta_p, _) in &expected {
            fs::remove_file(delta_p).unwrap();
        }
        fs::remove_file(&expected[1].1).unwrap();
        let bad_list = format!("{list}only_two\tcolumns\n");
        let list_path = dir.join("bad.tsv");
        fs::write(&list_path, &bad_list).unwrap();
        let o = ndelta(&["encode", "--list", p(&list_path)]);
        assert_eq!(o.status.code(), Some(1));
        let err = stderr(&o);
        assert!(err.contains(&format!("ndelta: {}:2: {}: no such file\n", list_path.display(), expected[1].1.display())), "{err}");
        assert!(err.contains(&format!("ndelta: {}:4: expected BASE<TAB>NEW<TAB>DELTA (or a JSON object)\n", list_path.display())), "{err}");
        assert!(err.ends_with("ndelta: 2 of 4 items failed (2 written; pass -f to overwrite on retry)\n"), "{err}");
        assert!(expected[0].2.exists() && !expected[1].2.exists() && expected[2].2.exists());
    }

    #[test]
    fn json_array_and_jsonl_histories_and_chained_dependencies() {
        let dir = scratch("list-json-history-chain");
        let noise = |seed: u64, len: usize| -> Vec<u8> {
            let mut x = seed;
            (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 24) as u8
                })
                .collect()
        };
        let v1 = noise(1, 40_000);
        let v2 = noise(2, 40_000);
        let mut v3 = v1.clone();
        v3.extend_from_slice(&v2);
        v3.extend_from_slice(b"\nv3-extra\n");
        let mut v4 = v2.clone();
        v4.extend_from_slice(&v1);
        v4.extend_from_slice(b"\nv4-extra\n");

        let (p1, p2, p3, p4) = (dir.join("v1.bin"), dir.join("v2.bin"), dir.join("v3.bin"), dir.join("v4.bin"));
        let (d2, d3, d4) = (dir.join("d2.nd"), dir.join("d3.nd"), dir.join("d4.nd"));
        fs::write(&p1, &v1).unwrap();
        fs::write(&p2, &v2).unwrap();
        fs::write(&p3, &v3).unwrap();
        fs::write(&p4, &v4).unwrap();

        // Also an independent item with spaces/Unicode (and a tab on Unix, illegal on Win32).
        let sp_base = dir.join("sp base.txt");
        let sp_new = dir.join(if cfg!(unix) { "sp\tnew.txt" } else { "sp café.txt" });
        let sp_delta = dir.join("sp delta.nd");
        let sp_b = b"hello world\n".repeat(400);
        let sp_n = [sp_b.clone(), b"extra line\n".to_vec()].concat();
        fs::write(&sp_base, &sp_b).unwrap();
        fs::write(&sp_new, &sp_n).unwrap();

        // Pretty-printed JSON array mixing:
        // - line 2: single-base pair writing d2 (encode) / v2 (decode)
        // - line 3: history referencing {"delta": d2} -> depends on line 2 during encode!
        // - line 4: full-file history [v1, v2, v3] -> depends on lines 2 & 3 during decode!
        // - line 5: independent item with space/tab in path
        let j = |path: &Path| {
            let s = path.display().to_string();
            let mut out = String::from("\"");
            for ch in s.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\t' => out.push_str("\\t"),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        };
        let manifest = format!(
            "[\n  {{\"base\": {}, \"new\": {}, \"delta\": {}}},\n  {{\"earlier\": [{}, {{\"delta\": {}}}], \"new\": {}, \"delta\": {}}},\n  {{\"earlier\": [{}, {}, {}], \"new\": {}, \"delta\": {}}},\n  {{\"base\": {}, \"new\": {}, \"delta\": {}}}\n]\n",
            j(&p1), j(&p2), j(&d2),
            j(&p1), j(&d2), j(&p3), j(&d3),
            j(&p1), j(&p2), j(&p3), j(&p4), j(&d4),
            j(&sp_base), j(&sp_new), j(&sp_delta),
        );
        let manifest_path = dir.join("batch.json");
        fs::write(&manifest_path, &manifest).unwrap();

        // Encode across 4 threads: line 3 automatically waits for line 2 to write d2.nd!
        ok(&ndelta(&["encode", "--threads", "4", "--list", p(&manifest_path)]));
        assert!(d2.exists() && d3.exists() && d4.exists() && sp_delta.exists());

        // Remove all NEW files, then decode across 4 threads using the EXACT same batch.json:
        // line 4 automatically waits for lines 2 & 3 to write v2.bin and v3.bin!
        for path in [&p2, &p3, &p4, &sp_new] {
            fs::remove_file(path).unwrap();
        }
        ok(&ndelta(&["decode", "--threads", "4", "--list", p(&manifest_path)]));
        assert_eq!(fs::read(&p2).unwrap(), v2);
        assert_eq!(fs::read(&p3).unwrap(), v3);
        assert_eq!(fs::read(&p4).unwrap(), v4);
        assert_eq!(fs::read(&sp_new).unwrap(), sp_n);

        // Mixed TSV + JSONL in one file + failed producer skips dependent item cleanly.
        let (x1, x2, xd) = (dir.join("x1"), dir.join("x2"), dir.join("xd.nd"));
        fs::write(&x1, &sp_b).unwrap();
        fs::write(&x2, &sp_n).unwrap();
        let missing = dir.join("missing.bin");
        let chain_out1 = dir.join("c1.nd");
        let chain_out2 = dir.join("c2.nd");
        let mixed = format!(
            "{}\t{}\t{}\n{{\"earlier\":[{}, {{\"delta\":{}}}], \"new\":{}, \"delta\":{}}}\n{}\t{}\t{}\n",
            missing.display(), p2.display(), chain_out1.display(),
            j(&p1), j(&chain_out1), j(&p3), j(&chain_out2),
            x1.display(), x2.display(), xd.display(),
        );
        let mixed_path = dir.join("mixed.list");
        fs::write(&mixed_path, &mixed).unwrap();
        let o = ndelta(&["encode", "--threads", "4", "--list", p(&mixed_path)]);
        assert_eq!(o.status.code(), Some(1));
        let err = stderr(&o);
        assert!(err.contains(&format!("{}:1: {}: no such file\n", mixed_path.display(), missing.display())), "{err}");
        assert!(err.contains(&format!("{}:2: skipped: depends on failed line 1 ('{}')\n", mixed_path.display(), chain_out1.display())), "{err}");
        assert!(xd.exists(), "independent TSV line 3 still succeeded");
        assert!(!chain_out1.exists() && !chain_out2.exists());
    }

    #[test]
    fn war_dependencies_and_relative_vs_absolute_paths_stay_consistent() {
        let dir = scratch("list-war-and-abs");
        let x_old = b"original-X-content\n".repeat(400);
        let x_new = b"overwritten-X-content\n".repeat(400);
        let a_old = b"base-A-content\n".repeat(400);
        let a_new = b"rebuilt-A-content\n".repeat(400);
        let out2_want = [&a_new[..], &x_old[..], b"extra\n"].concat();

        let (a_base, a_out, x_path, out2) = (dir.join("a_base"), dir.join("a_out"), dir.join("x"), dir.join("out2"));
        let (da, d2, dx) = (dir.join("da.nd"), dir.join("d2.nd"), dir.join("dx.nd"));
        fs::write(&a_base, &a_old).unwrap();
        fs::write(&da, ndelta::encode(&a_old[..], &a_new)).unwrap();
        fs::write(&d2, ndelta::encode(&[ndelta::Version::Data(&a_new[..]), ndelta::Version::Data(&x_old[..])][..], &out2_want).unwrap()).unwrap();
        fs::write(&dx, ndelta::encode(&x_old[..], &x_new)).unwrap();

        // 3-line WAR repro:
        // Line 1 writes a_out (relative), Line 2 reads [abs(a_out), x] -> writes out2,
        // Line 3 overwrites x -> must wait until Line 2 finishes reading original x!
        let manifest = format!(
            "[\n  {{\"base\": \"a_base\", \"new\": \"a_out\", \"delta\": \"da.nd\"}},\n  {{\"earlier\": [\"{}\", \"x\"], \"new\": \"out2\", \"delta\": \"d2.nd\"}},\n  {{\"base\": \"x\", \"new\": \"x\", \"delta\": \"dx.nd\"}}\n]\n",
            a_out.display().to_string().replace('\\', "\\\\"),
        );
        let manifest_path = dir.join("war.json");
        fs::write(&manifest_path, &manifest).unwrap();

        for threads in ["1", "4"] {
            fs::write(&x_path, &x_old).unwrap();
            let _ = fs::remove_file(&a_out);
            let _ = fs::remove_file(&out2);
            let o = command().current_dir(&dir).args(["decode", "-f", "--threads", threads, "--list", "war.json"]).stdin(Stdio::null()).output().unwrap();
            ok(&o);
            assert_eq!(fs::read(&a_out).unwrap(), a_new, "threads={threads}: a_out");
            assert_eq!(fs::read(&out2).unwrap(), out2_want, "threads={threads}: out2 read overwritten x!");
            assert_eq!(fs::read(&x_path).unwrap(), x_new, "threads={threads}: x");
        }
    }

    #[test]
    fn info_decode_and_decode_json_ignore_unused_corrupt_intervening_delta() {
        use super::info::json;
        let dir = scratch("info-decode-unused-delta");
        let v1 = b"version one content\n".repeat(400);
        let v2 = b"version two content\n".repeat(400);
        // v3 reverts exactly to v1 (only references 2 versions ago, ignoring v2).
        let d3 = ndelta::encode(&[ndelta::Version::Data(&v1[..]), ndelta::Version::Data(&v2[..])][..], &v1).unwrap();
        let (p1, bad_d2, p3, out) = (dir.join("v1"), dir.join("bad_d2.nd"), dir.join("d3.nd"), dir.join("out"));
        fs::write(&p1, &v1).unwrap();
        fs::write(&bad_d2, b"corrupt-unused-delta").unwrap();
        fs::write(&p3, &d3).unwrap();
        let o = ndelta(&["info", "--decode", p(&p1), "-d", p(&bad_d2), p(&p3)]);
        ok(&o);
        assert!(stdout(&o).contains(&format!("({} bytes)", thousands(v1.len() as u64))), "{}", stdout(&o));
        let dec = ndelta(&["decode", "--json", p(&p1), "-d", p(&bad_d2), p(&p3), "-o", p(&out)]);
        ok(&dec);
        let v = json::parse(&stdout(&dec)).unwrap();
        assert_eq!(v.get("base_bytes"), Some(&json::Value::Null), "{}", stdout(&dec));
        assert_eq!(fs::read(&out).unwrap(), v1);
    }

    #[test]
    fn malformed_json_array_aborts_before_writing_and_brackets_tsv_works() {
        let dir = scratch("list-malformed-array");
        let (b, n, d) = (dir.join("[]"), dir.join("{}"), dir.join("out.nd"));
        fs::write(&b, b"base data\n".repeat(200)).unwrap();
        fs::write(&n, b"new data\n".repeat(200)).unwrap();
        // Literal `[]` and `{}` TSV paths work cleanly.
        let tsv = dir.join("brackets.tsv");
        fs::write(&tsv, "[]\t{}\tout.nd\n").unwrap();
        let o = command().current_dir(&dir).args(["encode", "--list", "brackets.tsv"]).stdin(Stdio::null()).output().unwrap();
        ok(&o);
        assert!(d.exists());

        // Malformed JSON array starting with `null` aborts before running any item.
        let bad = dir.join("bad.json");
        let never = dir.join("never.nd");
        fs::write(&bad, format!("[\n  null\n  {{\"base\": \"[]\", \"new\": \"{{}}\", \"delta\": \"{}\"}}\n]\n", never.display().to_string().replace('\\', "\\\\"))).unwrap();
        let o = command().current_dir(&dir).args(["encode", "--list", p(&bad)]).stdin(Stdio::null()).output().unwrap();
        assert_eq!(o.status.code(), Some(1));
        assert!(!never.exists(), "malformed JSON array must abort before writing any item");
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_output_orders_subsequent_reader() {
        let dir = scratch("list-dangling-symlink");
        let base = b"hello dangling symlink\n".repeat(400);
        let new = [base.clone(), b"extra\n".to_vec()].concat();
        let (bp, np, real_d, out_p, link_d) = (dir.join("base"), dir.join("new"), dir.join("real.nd"), dir.join("rebuilt"), dir.join("link.nd"));
        fs::write(&bp, &base).unwrap();
        fs::write(&np, &new).unwrap();
        std::os::unix::fs::symlink(&real_d, &link_d).unwrap();
        // Line 1 writes through dangling `link.nd` -> creates `real.nd`; Line 2 reads `real.nd` as `-d` delta!
        let manifest = dir.join("m.json");
        fs::write(
            &manifest,
            format!(
                "[\n  {{\"base\": \"{}\", \"new\": \"{}\", \"delta\": \"{}\"}},\n  {{\"earlier\": [\"{}\", {{\"delta\": \"{}\"}}], \"new\": \"{}\", \"delta\": \"{}\"}}\n]\n",
                bp.display(), np.display(), link_d.display(),
                bp.display(), real_d.display(), np.display(), out_p.display(),
            ),
        )
        .unwrap();
        ok(&ndelta(&["encode", "--threads", "4", "--list", p(&manifest)]));
        assert!(real_d.exists() && out_p.exists());
    }

    #[test]
    fn minified_json_array_reports_distinct_item_numbers() {
        use super::info::json;
        let dir = scratch("list-minified-array");
        let m = dir.join("min.json");
        fs::write(&m, r#"[{"base":"missing1","new":"o1","delta":"d1"},{"base":"missing2","new":"o2","delta":"d2"}]"#).unwrap();
        let o = ndelta(&["decode", "--json", "--list", p(&m)]);
        assert_eq!(o.status.code(), Some(1));
        let v = json::parse(&stdout(&o)).unwrap();
        let Some(json::Value::Array(failed)) = v.get("failed") else { panic!("{}", stdout(&o)) };
        assert_eq!(failed.len(), 2);
        assert_eq!(failed[0].get("item"), Some(&json::Value::Number(1.0)));
        assert_eq!(failed[1].get("item"), Some(&json::Value::Number(2.0)));
    }
}

mod review {
    //! The fixes of the CLI-2 review.
    use super::*;

    /// Temporary files left in `dir`.
    fn temps(dir: &Path) -> Vec<String> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(".ndelta-")).collect()
    }

    #[test]
    fn another_commands_options_are_ignored_with_a_note() {
        let dir = scratch("compat");
        let (base, new, delta) = pair(&dir);
        let out = dir.join("out");
        for (extra, note) in [
            (&["-3"][..], "-3 has no effect on decode"),
            (&["--no-xz"], "--no-xz has no effect on decode"),
            (&["--stream"], "--stream has no effect on decode"),
            (&["--level", "5"], "--level has no effect on decode"),
            (&["--check"], "decode verifies checked deltas automatically (--check is an encode option)"),
        ] {
            let mut args = vec!["decode"];
            args.extend(extra);
            args.extend([p(&base), p(&delta), "-o", p(&out)]);
            let _ = fs::remove_file(&out);
            let o = ndelta(&args);
            assert_eq!(o.status.code(), Some(0), "{args:?}");
            assert_eq!(stderr(&o), format!("ndelta: {note}\n"));
            assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
        }
        let o = ndelta(&["info", p(&base), p(&delta), "-o", p(&dir.join("x"))]);
        assert_eq!(o.status.code(), Some(0));
        assert_eq!(stderr(&o), "ndelta: -o has no effect on info\n");
        assert!(stdout(&o).contains("format    ") && !dir.join("x").exists());
        // -q silences the notes too; unknown options stay usage errors.
        ok(&ndelta(&["decode", "-q", "-3", "-f", p(&base), p(&delta), "-o", p(&out)]));
        assert_eq!(ndelta(&["decode", "--frob", p(&base), p(&delta)]).status.code(), Some(2));
    }

    #[test]
    fn stream_with_a_history_is_refused() {
        let dir = scratch("stream-history");
        let (base, new, delta) = pair(&dir);
        let o = ndelta(&["encode", "--stream", p(&base), "-d", p(&delta), p(&new), "-o", p(&dir.join("d2"))]);
        assert_eq!(o.status.code(), Some(2));
        assert_eq!(stderr(&o), "ndelta: --stream takes one base, not a history\nTry 'ndelta encode --help'.\n");
    }

    #[test]
    fn option_values_that_look_like_options_are_values() {
        let dir = scratch("dash-values");
        let (base, new, delta) = pair(&dir);
        for name in ["-h", "--json", "--help"] {
            let o = command().current_dir(&dir).args(["decode", p(&base), p(&delta), "-o", name]).output().unwrap();
            ok(&o);
            assert_eq!(stdout(&o), "");
            assert_eq!(fs::read(dir.join(name)).unwrap(), fs::read(&new).unwrap(), "{name}");
        }
    }

    #[test]
    fn bad_output_paths_fail_before_any_work_and_leave_nothing() {
        let dir = scratch("bad-paths");
        let (base, new, _) = pair(&dir);
        for (target, why) in [("", "empty path"), ("nothere/", "path names a directory, not a file"), ("nothere/x", "parent directory does not exist")] {
            let o = command().current_dir(&dir).args(["encode", p(&base), p(&new), "-o", target]).output().unwrap();
            assert_eq!(o.status.code(), Some(1), "{target:?}");
            assert_eq!(stderr(&o), format!("ndelta: cannot write '{target}': {why}\n"));
            assert!(temps(&dir).is_empty(), "{target:?}: {:?}", temps(&dir));
        }
    }

    #[test]
    fn json_errors_with_stdout_gone_do_not_panic() {
        let dir = scratch("json-closed");
        let (base, _, _) = pair(&dir);
        for args in [vec!["info", "--json", p(&base), "nope"], vec!["encode", "--bogus", "--json"]] {
            let mut child = command().args(&args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            drop(child.stdout.take());
            let o = child.wait_with_output().unwrap();
            assert!(matches!(o.status.code(), Some(1 | 2)), "{args:?}: {:?} {}", o.status, stderr(&o));
            assert!(!stderr(&o).contains("panicked") && !stderr(&o).contains("internal error"), "{}", stderr(&o));
        }
    }

    #[test]
    fn a_long_file_name_can_be_written() {
        let dir = scratch("long-name");
        let (base, new, delta) = pair(&dir);
        let out = dir.join("n".repeat(250));
        ok(&ndelta(&["decode", p(&base), p(&delta), "-o", p(&out)]));
        assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
    }

    #[test]
    fn info_after_a_history_ending_in_a_delta() {
        let dir = scratch("info-history-delta");
        let v: Vec<Vec<u8>> = (0..3u32).map(|k| {
            let mut v = text(1, 3000);
            v.splice(1000..1000, text(20 + k, 30));
            v
        }).collect();
        let v0 = dir.join("v0");
        fs::write(&v0, &v[0]).unwrap();
        let d1 = dir.join("d1");
        fs::write(&d1, ndelta::encode(&v[0][..], &v[1])).unwrap();
        let history = [ndelta::Version::Data(&v[0][..]), ndelta::Version::Delta(&fs::read(&d1).unwrap()[..])];
        let d2 = dir.join("d2");
        fs::write(&d2, ndelta::encode(&history[..], &v[2]).unwrap()).unwrap();
        let o = ndelta(&["info", "--decode", p(&v0), "-d", p(&d1), p(&d2)]);
        ok(&o);
        let out = stdout(&o);
        assert!(out.contains("delta     ") && out.contains(&format!("({} bytes)", thousands(v[2].len() as u64))) && out.contains("\nformat    ") && out.contains("\nrequires  "), "{out}");
        assert!(!out.contains("0 earlier versions"), "{out}");
        let o = ndelta(&["info", "--decode", "--json", p(&v0), "-d", p(&d1), p(&d2)]);
        ok(&o);
        assert!(stdout(&o).contains(&format!("\"rebuilds_bytes\":{}", v[2].len())), "{}", stdout(&o));
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};

        /// Whether permissions bind this process (not root).
        fn bound(dir: &Path) -> bool {
            let probe = dir.join("probe");
            fs::write(&probe, b"x").unwrap();
            fs::set_permissions(&probe, fs::Permissions::from_mode(0o444)).unwrap();
            let bound = fs::OpenOptions::new().write(true).open(&probe).is_err();
            fs::set_permissions(&probe, fs::Permissions::from_mode(0o644)).unwrap();
            fs::remove_file(&probe).unwrap();
            bound
        }

        #[test]
        fn a_failed_final_flush_leaves_no_temporary_file() {
            let dir = scratch("flush-fails");
            let noise = |seed: u64| -> Vec<u8> {
                let mut x = seed;
                (0..3000).map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 24) as u8
                }).collect()
            };
            fs::write(dir.join("r1"), noise(3)).unwrap();
            fs::write(dir.join("r2"), noise(5)).unwrap();
            let o = Command::new("sh")
                .current_dir(&dir)
                .args(["-c", "trap '' XFSZ; ulimit -f 1; exec \"$0\" encode -0 r1 r2 -o tgt", env!("CARGO_BIN_EXE_ndelta")])
                .env_clear()
                .output()
                .unwrap();
            assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
            assert!(stderr(&o).starts_with("ndelta: cannot write 'tgt': "), "{}", stderr(&o));
            assert!(temps(&dir).is_empty(), "{:?}", temps(&dir));
            assert!(!dir.join("tgt").exists());
        }

        /// Waits until a `-vv` child has logged its temporary output line (handlers installed,
        /// temp file created, now waiting on stdin).
        fn wait_for_temp_line(stderr: std::process::ChildStderr) -> (String, std::io::BufReader<std::process::ChildStderr>) {
            use std::io::{BufRead, BufReader};
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).unwrap();
                assert!(n > 0, "ndelta exited before opening its temporary output");
                if line.contains("output:") && line.contains("via temp") {
                    return (line, reader);
                }
            }
        }

        #[test]
        fn sigterm_removes_the_temporary_file() {
            use std::ffi::c_int;
            use std::os::unix::process::{CommandExt, ExitStatusExt};

            #[allow(unsafe_code)]
            unsafe extern "C" {
                fn signal(signum: c_int, handler: usize) -> usize;
            }

            let dir = scratch("sigterm");
            let base = dir.join("a");
            fs::write(&base, b"base data for signal test\n").unwrap();
            // The test runner itself may inherit SIG_IGN (for example SIGHUP under nohup or
            // a headless runner); reset the tested signals to SIG_DFL before exec so ndelta
            // installs its handler rather than preserving the runner's SIG_IGN.
            for (name, sig) in [("TERM", 15), ("INT", 2), ("HUP", 1)] {
                let mut cmd = command();
                let reset_signals = || {
                    for s in [1, 2, 13, 15] {
                        // SAFETY: `signal(s, SIG_DFL)` is async-signal-safe.
                        #[allow(unsafe_code)]
                        unsafe {
                            signal(s, 0);
                        }
                    }
                    Ok(())
                };
                // SAFETY: `reset_signals` calls only async-signal-safe `signal`.
                #[allow(unsafe_code)]
                unsafe {
                    cmd.pre_exec(reset_signals);
                }
                let mut child = cmd
                    .current_dir(&dir)
                    .args(["encode", "-vv", "a", "-", "-o", "out"])
                    .stdin(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let _stdin = child.stdin.take().unwrap();
                let err = child.stderr.take().unwrap();
                let (line, _err) = wait_for_temp_line(err);
                assert!(!temps(&dir).is_empty(), "{name}: expected temp file ({line})");
                Command::new("kill").args([&format!("-{name}"), &child.id().to_string()]).status().unwrap();
                let status = child.wait().unwrap();
                assert_eq!(status.signal(), Some(sig), "{name}: expected signal death, got {status:?}");
                assert!(temps(&dir).is_empty(), "{name}: {:?}", temps(&dir));
                assert!(!dir.join("out").exists(), "{name}: target should not exist");
            }
        }

        #[test]
        fn sighup_ignored_at_start_stays_ignored() {
            use std::io::Read;
            let dir = scratch("nohup");
            let base = dir.join("a");
            fs::write(&base, b"base data for nohup\n").unwrap();
            let new = b"base data for nohup, changed\n";
            let mut child = Command::new("sh")
                .current_dir(&dir)
                .args(["-c", "trap '' HUP; exec \"$0\" encode -vv a - -o out", env!("CARGO_BIN_EXE_ndelta")])
                .env_clear()
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let err = child.stderr.take().unwrap();
            let (_, mut err) = wait_for_temp_line(err);
            Command::new("kill").args(["-HUP", &child.id().to_string()]).status().unwrap();
            stdin.write_all(new).unwrap();
            drop(stdin);
            let mut rest = String::new();
            let _ = err.read_to_string(&mut rest);
            let status = child.wait().unwrap();
            assert_eq!(status.code(), Some(0), "inherited SIG_IGN for SIGHUP must survive: {status:?}\n{rest}");
            let delta = fs::read(dir.join("out")).unwrap();
            assert_eq!(ndelta::decode(b"base data for nohup\n", &delta).unwrap(), new);
        }

        #[test]
        fn a_read_only_target_is_refused() {
            let dir = scratch("read-only");
            if !bound(&dir) {
                eprintln!("skipped: running as root (permissions do not bind)");
                return;
            }
            let (base, _, delta) = pair(&dir);
            let out = dir.join("out");
            fs::write(&out, b"kept").unwrap();
            fs::set_permissions(&out, fs::Permissions::from_mode(0o444)).unwrap();
            let o = ndelta(&["decode", p(&base), p(&delta), "-o", p(&out)]);
            assert_eq!(o.status.code(), Some(1));
            assert_eq!(stderr(&o), format!("ndelta: cannot write '{}': file is read-only (make it writable, or choose another path)\n", out.display()));
            assert_eq!(fs::read(&out).unwrap(), b"kept");
        }

        #[test]
        fn links_are_followed_also_dangling_ones() {
            let dir = scratch("links");
            let (base, new, delta) = pair(&dir);
            let (link, dangling) = (dir.join("link"), dir.join("dangling"));
            fs::write(dir.join("real"), b"old").unwrap();
            symlink("real", &link).unwrap();
            symlink("not-yet", &dangling).unwrap();
            for l in [&link, &dangling] {
                ok(&ndelta(&["decode", "-f", p(&base), p(&delta), "-o", p(l)]));
                assert!(fs::symlink_metadata(l).unwrap().file_type().is_symlink(), "the link is kept");
                assert_eq!(fs::read(l).unwrap(), fs::read(&new).unwrap());
            }
            assert_eq!(fs::read(dir.join("not-yet")).unwrap(), fs::read(&new).unwrap());
        }

        #[test]
        fn a_folder_without_room_for_a_temporary_file_is_written_in_place_unless_an_input() {
            let dir = scratch("read-only-folder");
            if !bound(&dir) {
                eprintln!("skipped: running as root (permissions do not bind)");
                return;
            }
            let (base, new, delta) = pair(&dir);
            let locked = dir.join("locked");
            fs::create_dir(&locked).unwrap();
            let (out, inner_base) = (locked.join("out"), locked.join("base"));
            fs::write(&out, b"old").unwrap();
            fs::copy(&base, &inner_base).unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
            let o = ndelta(&["decode", "-f", p(&base), p(&delta), "-o", p(&out)]);
            let o2 = ndelta(&["decode", "-f", p(&inner_base), p(&delta), "-o", p(&inner_base)]);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            ok(&o);
            assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
            assert_eq!(o2.status.code(), Some(1));
            assert!(stderr(&o2).contains("output is also an input"), "{}", stderr(&o2));
            assert_eq!(fs::read(&inner_base).unwrap(), fs::read(&base).unwrap(), "the input is intact");
        }

        #[test]
        fn overwriting_preserves_unix_permissions() {
            let dir = scratch("preserve-mode");
            let (base, new, delta) = pair(&dir);
            let out = dir.join("out");
            fs::write(&out, b"old").unwrap();
            fs::set_permissions(&out, fs::Permissions::from_mode(0o640)).unwrap();
            ok(&ndelta(&["decode", "-f", p(&base), p(&delta), "-o", p(&out)]));
            assert_eq!(fs::read(&out).unwrap(), fs::read(&new).unwrap());
            assert_eq!(fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o640);
        }

        /// Opens a fresh 80x24 POSIX pseudoterminal `(master, slave)` pair with `FD_CLOEXEC`
        /// on the master so child processes never keep the master open.
        fn open_pty() -> (fs::File, fs::File) {
            use std::ffi::{CStr, OsStr, c_char, c_int, c_ulong};
            use std::os::fd::{AsRawFd, FromRawFd};
            use std::os::unix::ffi::OsStrExt;
            use std::sync::Mutex;

            #[repr(C)]
            struct Winsize {
                rows: u16,
                cols: u16,
                x: u16,
                y: u16,
            }

            #[allow(unsafe_code)]
            unsafe extern "C" {
                fn posix_openpt(flags: c_int) -> c_int;
                fn grantpt(fd: c_int) -> c_int;
                fn unlockpt(fd: c_int) -> c_int;
                fn ptsname(fd: c_int) -> *const c_char;
                fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
                fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
            }

            const O_RDWR: c_int = 2;
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            const O_NOCTTY: c_int = 0x2_0000;
            #[cfg(all(any(target_os = "linux", target_os = "android"), any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6")))]
            const O_NOCTTY: c_int = 0x0800;
            #[cfg(all(any(target_os = "linux", target_os = "android"), any(target_arch = "sparc", target_arch = "sparc64")))]
            const O_NOCTTY: c_int = 0x8000;
            #[cfg(all(any(target_os = "linux", target_os = "android"), not(any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))))]
            const O_NOCTTY: c_int = 0x0100;
            #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios")))]
            const O_NOCTTY: c_int = 0x8000;

            #[cfg(all(any(target_os = "linux", target_os = "android"), not(any(target_arch = "powerpc", target_arch = "powerpc64", target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))))]
            const TIOCSWINSZ: c_ulong = 0x5414;
            #[cfg(any(not(any(target_os = "linux", target_os = "android")), target_arch = "powerpc", target_arch = "powerpc64", target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))]
            const TIOCSWINSZ: c_ulong = 0x8008_7467;

            const F_SETFD: c_int = 2;
            const FD_CLOEXEC: c_int = 1;

            // `ptsname` returns a pointer to static storage, so serialize opening the pair.
            static PTY_OPEN: Mutex<()> = Mutex::new(());
            let (master, slave) = {
                let _lock = PTY_OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                // SAFETY: opens a new pseudoterminal master descriptor.
                #[allow(unsafe_code)]
                let fd = unsafe { posix_openpt(O_RDWR | O_NOCTTY) };
                assert!(fd >= 0, "posix_openpt failed: {}", std::io::Error::last_os_error());
                // SAFETY: `fd` is a freshly opened owned file descriptor.
                #[allow(unsafe_code)]
                let master = unsafe { fs::File::from_raw_fd(fd) };
                // SAFETY: sets `FD_CLOEXEC` on our master fd so the child never inherits it.
                #[allow(unsafe_code)]
                let cloexec = unsafe { fcntl(master.as_raw_fd(), F_SETFD, FD_CLOEXEC) };
                assert_eq!(cloexec, 0, "fcntl(FD_CLOEXEC) failed: {}", std::io::Error::last_os_error());
                // SAFETY: valid PTY master fd.
                #[allow(unsafe_code)]
                let granted = unsafe { grantpt(master.as_raw_fd()) };
                assert_eq!(granted, 0, "grantpt failed: {}", std::io::Error::last_os_error());
                // SAFETY: valid PTY master fd.
                #[allow(unsafe_code)]
                let unlocked = unsafe { unlockpt(master.as_raw_fd()) };
                assert_eq!(unlocked, 0, "unlockpt failed: {}", std::io::Error::last_os_error());
                // SAFETY: valid PTY master fd; serialized by `PTY_OPEN`.
                #[allow(unsafe_code)]
                let name_ptr = unsafe { ptsname(master.as_raw_fd()) };
                assert!(!name_ptr.is_null(), "ptsname failed: {}", std::io::Error::last_os_error());
                // SAFETY: `ptsname` returned a non-null NUL-terminated path while `PTY_OPEN` is held.
                #[allow(unsafe_code)]
                let slave_bytes = unsafe { CStr::from_ptr(name_ptr) }.to_bytes().to_vec();
                let slave_path = Path::new(OsStr::from_bytes(&slave_bytes));
                let slave = fs::OpenOptions::new().read(true).write(true).open(slave_path).unwrap();
                (master, slave)
            };

            let ws = Winsize { rows: 24, cols: 80, x: 0, y: 0 };
            // SAFETY: `TIOCSWINSZ` reads one `Winsize` from the pointer given.
            #[allow(unsafe_code)]
            let sized = unsafe { ioctl(slave.as_raw_fd(), TIOCSWINSZ, &raw const ws) };
            assert_eq!(sized, 0, "ioctl(TIOCSWINSZ) failed: {}", std::io::Error::last_os_error());
            (master, slave)
        }

        /// Runs `ndelta` attached to a fresh 80x24 POSIX PTY, sending `reply` once `wait_for`
        /// appears (if non-empty) and reading until the child exits (EOF / EIO on the master).
        /// A generous upper bound acts only as a hang guard that fails loudly.
        fn run_pty(args: &[&str], env: &[(&str, &str)], wait_for: &str, reply: &str) -> (i32, String) {
            use std::ffi::{c_int, c_short};
            use std::os::fd::AsRawFd;
            use std::os::unix::process::CommandExt;
            use std::time::{Duration, Instant};

            #[repr(C)]
            struct PollFd {
                fd: c_int,
                events: c_short,
                revents: c_short,
            }

            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
            type Nfds = std::ffi::c_uint;
            #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly")))]
            type Nfds = std::ffi::c_ulong;

            #[allow(unsafe_code)]
            unsafe extern "C" {
                fn setsid() -> c_int;
                fn poll(fds: *mut PollFd, nfds: Nfds, timeout: c_int) -> c_int;
            }

            const POLLIN: c_short = 1;
            const EIO: i32 = 5;

            let (mut master, slave) = open_pty();
            let slave_in = slave.try_clone().unwrap();
            let slave_out = slave.try_clone().unwrap();
            let mut c = command();
            for &(k, v) in env {
                c.env(k, v);
            }
            let detach = || {
                // SAFETY: `setsid` is async-signal-safe.
                #[allow(unsafe_code)]
                unsafe {
                    setsid();
                }
                Ok(())
            };
            // SAFETY: `detach` calls only async-signal-safe `setsid`.
            #[allow(unsafe_code)]
            unsafe {
                c.pre_exec(detach);
            }
            let mut child = c
                .args(args)
                .stdin(Stdio::from(slave_in))
                .stdout(Stdio::from(slave_out))
                .stderr(Stdio::from(slave))
                .spawn()
                .unwrap();
            // Drop `c` now so the parent closes its copies of the slave PTY descriptors and
            // `master` observes EOF / EIO as soon as the child exits.
            drop(c);

            let mut buf = Vec::new();
            let mut sent = reply.is_empty();
            // Generous hang guard only; normal runs end as soon as the child exits (EOF / EIO).
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                if !sent && (wait_for.is_empty() || String::from_utf8_lossy(&buf).contains(wait_for)) {
                    master.write_all(reply.as_bytes()).unwrap();
                    sent = true;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "PTY child hung for 60s (args={args:?}, wait_for={wait_for:?}, sent={sent}): {:?}",
                        String::from_utf8_lossy(&buf)
                    );
                }
                let timeout_ms = c_int::try_from(remaining.as_millis()).unwrap_or(c_int::MAX).max(1);
                let mut pfd = PollFd { fd: master.as_raw_fd(), events: POLLIN, revents: 0 };
                // SAFETY: `pfd` points to one valid `PollFd` for our open master fd.
                #[allow(unsafe_code)]
                let ready = unsafe { poll(&raw mut pfd, 1, timeout_ms) };
                if ready < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    panic!("poll on PTY master failed: {err}");
                }
                if ready == 0 {
                    continue;
                }
                let mut chunk = [0u8; 4096];
                match master.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.raw_os_error() == Some(EIO) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => panic!("read from PTY master failed: {e}"),
                }
            }
            drop(master);
            let status = child.wait().unwrap();
            let text = String::from_utf8_lossy(&buf).into_owned();
            assert!(sent, "PTY child exited before {wait_for:?} appeared (status={status:?}): {text:?}");
            (status.code().unwrap_or(-1), text)
        }

        #[test]
        fn pty_refuses_binary_stdout_unless_dash_and_prompts_before_overwrite() {
            let dir = scratch("pty-tty");
            let (base, new, delta) = pair(&dir);
            let expected = fs::read(&new).unwrap();
            // Refuses binary stdout to a terminal (exit 2); `-o -` overrides it (exit 0).
            let (code, out) = run_pty(&["encode", p(&base), p(&new)], &[("NO_COLOR", "1")], "", "");
            assert_eq!(code, 2, "{out}");
            assert!(out.contains("-o -"), "{out}");
            let (code, _) = run_pty(&["encode", "-q", p(&base), p(&new), "-o", "-"], &[("NO_COLOR", "1")], "", "");
            assert_eq!(code, 0);
            // Interactive [y/N] overwrite prompt: y and yes overwrite; n, empty, and EOF keep old.
            let target = dir.join("out");
            for (reply, want_code, overwrites) in [("y\n", 0, true), ("yes\n", 0, true), ("n\n", 1, false), ("\n", 1, false), ("\x04", 1, false)] {
                fs::write(&target, b"kept").unwrap();
                let (code, out) = run_pty(&["decode", p(&base), p(&delta), "-o", p(&target)], &[("NO_COLOR", "1")], "[y/N] ", reply);
                assert_eq!(code, want_code, "reply {reply:?}: {out}");
                assert!(out.contains("already exists. Overwrite? [y/N]"), "reply {reply:?}: {out}");
                if overwrites {
                    assert_eq!(fs::read(&target).unwrap(), expected, "reply {reply:?}");
                } else {
                    assert_eq!(fs::read(&target).unwrap(), b"kept", "reply {reply:?}");
                }
            }
        }

        #[test]
        fn pty_wraps_errors_to_columns_and_ignores_tiny_columns() {
            let (c30, out30) = run_pty(&["encode", "--limit", "index-bits", "a", "b"], &[("NO_COLOR", "1"), ("COLUMNS", "30")], "", "");
            let (c10, out10) = run_pty(&["encode", "--limit", "index-bits", "a", "b"], &[("NO_COLOR", "1"), ("COLUMNS", "10")], "", "");
            assert_eq!((c30, c10), (2, 2));
            let lines30: Vec<&str> = out30.lines().filter(|l| !l.trim().is_empty()).collect();
            let lines10: Vec<&str> = out10.lines().filter(|l| !l.trim().is_empty()).collect();
            assert!(out30.contains("error:"), "{out30}");
            // COLUMNS=30 wraps into more lines than COLUMNS=10 (which is < 20 and ignored -> 80).
            assert!(lines30.len() > lines10.len(), "COLUMNS=30 ({lines30:?}) should wrap more than ignored COLUMNS=10 ({lines10:?})");
        }
    }
}

/// Help, color and the documents made from the one table.
mod docs {
    use super::*;
    use super::info::json;

    /// Every help screen: name, arguments.
    const SCREENS: [(&str, &[&str]); 6] = [
        ("overview", &[]),
        ("help", &["--help"]),
        ("encode", &["encode", "--help"]),
        ("encode-all", &["encode", "--help-all"]),
        ("decode", &["decode", "--help"]),
        ("info", &["info", "--help"]),
    ];

    /// Help screens mirrored into `README.md` (`<!-- help NAME -->` blocks).
    const README_SCREENS: [(&str, &[&str]); 4] = [
        ("help", &["--help"]),
        ("encode", &["encode", "--help"]),
        ("decode", &["decode", "--help"]),
        ("info", &["info", "--help"]),
    ];

    /// A screen's text (the overview is on stderr).
    fn screen(args: &[&str]) -> String {
        let o = ndelta(args);
        if args.is_empty() { stderr(&o) } else { stdout(&o) }
    }

    #[test]
    fn help_fits_80_columns() {
        for (name, args) in SCREENS {
            for line in screen(args).lines() {
                assert!(line.chars().count() <= 79, "{name}: {} columns: {line}", line.chars().count());
            }
        }
    }

    fn golden(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name)
    }

    /// `text` against the stored `name` (written instead with `NDELTA_BLESS=1`).
    fn check(name: &str, text: &str) {
        let path = golden(name);
        if std::env::var_os("NDELTA_BLESS").is_some() {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
        }
        let stored = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e} (bless with NDELTA_BLESS=1)"));
        assert!(stored == text, "{name} changed (if intended: NDELTA_BLESS=1 cargo test -p ndelta-cli docs)\n{text}");
    }

    #[test]
    fn help_screens_and_the_man_page_match_their_golden_files() {
        for (name, args) in SCREENS {
            check(&format!("{name}.txt"), &screen(args));
        }
        let man = ndelta(&["manpage"]);
        ok(&man);
        check("ndelta.1", &stdout(&man));
    }

    #[test]
    fn the_man_page_lists_every_command_and_option() {
        let man = stdout(&ndelta(&["manpage"]));
        assert!(man.starts_with(".TH NDELTA 1 "), "{man}");
        for name in ["encode", "decode", "info", "\\-\\-threads", "\\-\\-max\\-output", "\\-\\-max\\-memory", "\\-\\-list", "\\-\\-no\\-words", "\\-\\-color", "\\-f", "ENVIRONMENT", "EXIT STATUS"] {
            assert!(man.contains(name), "{name}");
        }
    }

    /// The README path: packaged crates copy `../../README.md` into the crate root alongside `Cargo.toml.orig`.
    fn readme_path() -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        if root.join("Cargo.toml.orig").exists() { root.join("README.md") } else { root.join("../../README.md") }
    }

    /// The README's command reference: each `<!-- help NAME -->` block holds the screen.
    #[test]
    fn the_readme_reference_is_the_help_the_tool_prints() {
        let path = readme_path();
        let mut readme = fs::read_to_string(&path).unwrap();
        for (name, args) in README_SCREENS {
            let open = format!("<!-- help {name} -->\n```text\n");
            let start = readme.find(&open).unwrap_or_else(|| panic!("README has no {open:?} block")) + open.len();
            let end = start + readme[start..].find("```\n<!-- /help -->").unwrap();
            let text = screen(args);
            if std::env::var_os("NDELTA_BLESS").is_some() {
                readme.replace_range(start..end, &text);
                fs::write(&path, &readme).unwrap();
                continue;
            }
            assert!(readme[start..end] == text, "README's {name} reference differs from the tool's (NDELTA_BLESS=1 rewrites it)");
        }
    }

    /// Every option the README names is one of the tool's (other tools' options listed here), and
    /// its environment variables are the man page's.
    #[test]
    fn the_readme_names_only_options_and_variables_the_tool_has() {
        let readme = fs::read_to_string(readme_path()).unwrap();
        let help: String = SCREENS.iter().map(|(_, args)| screen(args)).collect();
        // cargo's, tar's, the zstd and gzip tools', the linker's, and the README's `--name=value` pattern.
        let others = ["--bin", "--git", "--path", "--profile", "--target", "--zstd", "--patch-from", "--ultra", "--rsyncable", "--symbol-ordering-file", "--name"];
        let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        let mut named = std::collections::BTreeSet::new();
        for (at, _) in readme.match_indices("--") {
            let before = readme[..at].chars().next_back();
            let rest: String = readme[at + 2..].chars().take_while(|&c| word(c)).collect();
            if before.is_some_and(word) || !rest.starts_with(|c: char| c.is_ascii_lowercase()) {
                continue;
            }
            named.insert(format!("--{rest}"));
        }
        for option in &named {
            // `--no-…` names a family: some option starts with it.
            let family = option.ends_with('-');
            let shown = help.match_indices(option.as_str()).any(|(at, _)| family || !help[at + option.len()..].starts_with(word));
            assert!(shown || others.contains(&option.as_str()), "README names {option}, which the tool's help does not");
        }
        let man = stdout(&ndelta(&["manpage"]));
        let vars = |text: &str| -> std::collections::BTreeSet<String> {
            text.match_indices("NDELTA_").map(|(at, _)| text[at..].chars().take_while(|&c| c.is_ascii_uppercase() || c == '_').collect()).collect()
        };
        assert_eq!(vars(&readme), vars(&man[man.find(".SH ENVIRONMENT").unwrap()..]), "README's NDELTA_ variables and the man page's");
    }

    fn has_escapes(o: &Output) -> bool {
        o.stdout.contains(&0x1b) || o.stderr.contains(&0x1b)
    }

    /// Runs with `vars` set (the rest of the environment cleared).
    fn with_env(args: &[&str], vars: &[(&str, &str)]) -> Output {
        command().args(args).envs(vars.iter().copied()).stdin(Stdio::null()).output().unwrap()
    }

    #[test]
    fn no_color_when_piped() {
        assert!(!has_escapes(&ndelta(&["--help"])));
        assert!(!has_escapes(&ndelta(&["encode", "--levle", "a", "b"])));
    }

    #[test]
    fn no_color_with_no_color_set() {
        assert!(!has_escapes(&with_env(&["--help"], &[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")])));
    }

    #[test]
    fn no_color_with_color_never() {
        assert!(!has_escapes(&with_env(&["--help", "--color=never"], &[("CLICOLOR_FORCE", "1")])));
        assert!(!has_escapes(&with_env(&["--color", "never", "encode", "--help"], &[("NDELTA_COLOR", "always")])), "the option wins over the environment");
    }

    #[test]
    fn color_when_asked() {
        for o in [
            ndelta(&["--help", "--color=always"]),
            ndelta(&["--color", "always", "decode", "--help"]),
            with_env(&["info", "--help"], &[("NDELTA_COLOR", "always")]),
            with_env(&["--help"], &[("CLICOLOR_FORCE", "1")]),
        ] {
            ok(&o);
            assert!(o.stdout.contains(&0x1b), "{}", stdout(&o));
            // Escapes only: the text is the same.
            let plain = String::from_utf8_lossy(&o.stdout).split('\x1b').map(|part| part.split_once('m').map_or(part, |(_, rest)| rest)).collect::<String>();
            assert!(plain.contains("Usage:") || plain.contains("Commands:"), "{plain}");
        }
        let o = ndelta(&["--color=sometimes", "--help"]);
        assert_eq!(o.status.code(), Some(2));
        assert!(stderr(&o).contains("--color takes always, never or auto"), "{}", stderr(&o));
    }

    #[test]
    fn json_summaries_for_encode_and_decode() {
        let dir = scratch("json-summary");
        let (base, new, _) = pair(&dir);
        let (delta, out) = (dir.join("d"), dir.join("o"));
        let (d, o) = (&delta, &out);
        let encoded = ndelta(&["encode", "--json", "-5", p(&base), p(&new), "-o", p(d)]);
        ok(&encoded);
        let v = json::parse(&stdout(&encoded)).unwrap();
        assert_eq!(v.get("delta_bytes"), Some(&json::Value::Number(fs::metadata(d).unwrap().len() as f64)));
        assert_eq!(v.get("new_bytes"), Some(&json::Value::Number(fs::metadata(&new).unwrap().len() as f64)));
        assert_eq!(v.get("level"), Some(&json::Value::Number(5.0)));
        let decoded = ndelta(&["decode", "--json", p(&base), p(d), "-o", p(o)]);
        ok(&decoded);
        let v = json::parse(&stdout(&decoded)).unwrap();
        assert_eq!(v.get("new_bytes"), Some(&json::Value::Number(fs::metadata(&new).unwrap().len() as f64)));
        // Data on stdout and a summary there too: a usage error, in JSON.
        let usage = ndelta(&["encode", "--json", p(&base), p(&new)]);
        assert_eq!(usage.status.code(), Some(2));
        assert!(json::parse(&stdout(&usage)).unwrap().get("usage").is_some(), "{}", stdout(&usage));
        // A failure in JSON too.
        let failed = ndelta(&["decode", "--json", p(&base), p(&dir.join("none")), "-o", p(&dir.join("o2"))]);
        assert_eq!(failed.status.code(), Some(1));
        assert!(json::parse(&stdout(&failed)).unwrap().get("error").is_some());
    }

    #[test]
    fn debug_lines_with_vv_or_ndelta_log() {
        let dir = scratch("debug");
        let (base, new, _) = pair(&dir);
        let d = dir.join("d");
        for o in [
            ndelta(&["encode", "-vv", p(&base), p(&new), "-o", p(&d)]),
            with_env(&["encode", "-f", p(&base), p(&new), "-o", p(&d)], &[("NDELTA_LOG", "debug")]),
            with_env(&["encode", "-f", p(&base), p(&new), "-o", p(&d)], &[("NDELTA_LOG", "trace")]),
        ] {
            assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
            let err = stderr(&o);
            assert!(err.lines().any(|l| l.starts_with("debug ") && l.contains("encode at level 3, threads: ")), "{err}");
            assert!(err.contains("BASE '") && err.contains("output: '"), "{err}");
        }
        let o = with_env(&["encode", "-f", p(&base), p(&new), "-o", p(&d)], &[("NDELTA_THREADS", "two")]);
        assert_eq!(o.status.code(), Some(2));
        assert!(stderr(&o).contains("NDELTA_THREADS: not a number: two"), "{}", stderr(&o));
        ok(&with_env(&["encode", "-f", "--threads", "1", p(&base), p(&new), "-o", p(&d)], &[("NDELTA_THREADS", "two")]));
    }

    #[test]
    fn a_missing_file_suggests_the_nearest_name() {
        let dir = scratch("names");
        let (base, _, delta) = pair(&dir);
        fs::copy(&delta, dir.join("README.nd")).unwrap();
        let o = ndelta(&["decode", p(&base), p(&dir.join("raedme.nd")), "-o", p(&dir.join("o"))]);
        assert_eq!(o.status.code(), Some(1));
        assert!(stderr(&o).contains(&format!("(did you mean '{}'?)", dir.join("README.nd").display())), "{}", stderr(&o));
    }

    #[test]
    fn combined_short_flags() {
        let dir = scratch("combined");
        let (base, new, _) = pair(&dir);
        let d = dir.join("d");
        ok(&ndelta(&["encode", p(&base), p(&new), "-o", p(&d)]));
        ok(&ndelta(&["encode", "-qf", p(&base), p(&new), "-o", p(&d)]));
        let o = ndelta(&["encode", "-vf", p(&base), p(&new), "-o", p(&d)]);
        assert!(stderr(&o).starts_with("wrote "), "{}", stderr(&o));
        assert_eq!(ndelta(&["encode", "-qx", p(&base), p(&new)]).status.code(), Some(2));
    }
}

/// A named pipe at `dir/name` giving `data` once to its first reader (a thread writes it).
/// On [`Self::finish`] (or `Drop`), opens the read end non-blocking if the writer is still waiting
/// in `open(O_WRONLY)` so a regression that exits before opening the FIFO fails with a clear
/// assertion instead of hanging on `join()`.
#[cfg(unix)]
struct Fifo {
    path: PathBuf,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    writer: Option<std::thread::JoinHandle<bool>>,
}

#[cfg(unix)]
impl Fifo {
    fn new(dir: &Path, name: &str, data: Vec<u8>) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let path = dir.join(name);
        assert!(Command::new("mkfifo").arg(&path).status().unwrap().success());
        let at = path.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let writer = std::thread::spawn(move || {
            if stop.load(Ordering::Acquire) {
                return false;
            }
            // The reader may stop early (a refusal) or never open the FIFO on a regression.
            match fs::OpenOptions::new().write(true).open(&at) {
                Ok(mut f) => !stop.load(Ordering::Acquire) && f.write_all(&data).is_ok(),
                Err(_) => false,
            }
        });
        Self { path, cancel, writer: Some(writer) }
    }

    fn arg(&self) -> std::ffi::OsString {
        self.path.clone().into_os_string()
    }

    fn finish(mut self) -> bool {
        self.drain_and_join()
    }

    fn drain_and_join(&mut self) -> bool {
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::Ordering;

        #[cfg(all(any(target_os = "linux", target_os = "android"), any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6")))]
        const O_NONBLOCK: i32 = 0x0080;
        #[cfg(all(any(target_os = "linux", target_os = "android"), any(target_arch = "sparc", target_arch = "sparc64")))]
        const O_NONBLOCK: i32 = 0x4000;
        #[cfg(all(any(target_os = "linux", target_os = "android"), not(any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))))]
        const O_NONBLOCK: i32 = 0x0800;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK: i32 = 0x0004;

        let Some(handle) = self.writer.take() else { return false };
        self.cancel.store(true, Ordering::Release);
        // If the child exited without opening the FIFO, the writer is blocked in open(O_WRONLY);
        // opening the read end with O_NONBLOCK unblocks it immediately so join() never hangs.
        while !handle.is_finished() {
            let _ = fs::OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(&self.path);
            std::thread::yield_now();
        }
        handle.join().unwrap()
    }
}

#[cfg(unix)]
impl Drop for Fifo {
    fn drop(&mut self) {
        if self.writer.is_some() {
            let _ = self.drain_and_join();
        }
    }
}

/// Inputs that are pipes (a FIFO, as `<(cmd)` gives) have no length to trust (0): they are read
/// to their end, never mapped, and `--stream`, which needs NEW's length first, refuses one
/// (release review 3 RB-5: it wrote a delta of 0 bytes and exited 0; decode -vv read the delta
/// twice and failed; info took the base for empty).
#[cfg(unix)]
#[test]
fn pipes_are_read_to_their_end() {
    let dir = scratch("pipes");
    let base: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let mut new = base.clone();
    new.splice(1000..1000, b"inserted".iter().copied());
    fs::write(dir.join("base"), &base).unwrap();
    fs::write(dir.join("new"), &new).unwrap();
    let p = |name: &str| dir.join(name).into_os_string();
    // --stream from a pipe: refused, nothing written.
    let pipe = Fifo::new(&dir, "new-stream", new.clone());
    let o = ndelta(&["encode".into(), "--stream".into(), p("base"), pipe.arg(), "-o".into(), p("streamed")]);
    let _ = pipe.finish();
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
    assert!(stderr(&o).contains("not from a pipe"), "{}", stderr(&o));
    assert!(!dir.join("streamed").exists());
    // NEW from a pipe: all of it, and its length reported.
    let pipe = Fifo::new(&dir, "new-pipe", new.clone());
    let o = ndelta(&["encode".into(), "--json".into(), p("base"), pipe.arg(), "-o".into(), p("delta")]);
    let wrote_new = pipe.finish();
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(wrote_new, "encode did not read NEW FIFO to EOF: {}", stderr(&o));
    assert!(stdout(&o).contains(&format!("\"new_bytes\":{}", new.len())), "{}", stdout(&o));
    // DELTA from a pipe, with -vv (which reads a regular delta twice): decoded, and says pipe (not stdin).
    let delta = fs::read(dir.join("delta")).unwrap();
    let pipe = Fifo::new(&dir, "delta-pipe", delta.clone());
    let o = ndelta(&["decode".into(), "-vv".into(), p("base"), pipe.arg(), "-o".into(), p("out")]);
    let wrote_delta = pipe.finish();
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(wrote_delta, "decode -vv did not read DELTA FIFO to EOF: {}", stderr(&o));
    assert!(stderr(&o).contains("from pipe"), "{}", stderr(&o));
    assert_eq!(fs::read(dir.join("out")).unwrap(), new);
    // BASE and DELTA from pipes for info: both read to their end.
    let base_pipe = Fifo::new(&dir, "base-pipe", base.clone());
    let delta_pipe = Fifo::new(&dir, "info-delta-pipe", delta.clone());
    let o = ndelta(&["info".into(), "--json".into(), base_pipe.arg(), delta_pipe.arg()]);
    let wrote_base = base_pipe.finish();
    let wrote_info_delta = delta_pipe.finish();
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(wrote_base, "info did not read BASE FIFO to EOF: {}", stderr(&o));
    assert!(wrote_info_delta, "info did not read DELTA FIFO to EOF: {}", stderr(&o));
    assert!(stdout(&o).contains(&format!("\"rebuilds_bytes\":{}", new.len())), "{}", stdout(&o));
    // Non-regular output (/dev/null): writes in place without prompting or failing.
    let o = ndelta(&["decode".into(), p("base"), p("delta"), "-o".into(), "/dev/null".into()]);
    assert!(o.status.success(), "{}", stderr(&o));
}
