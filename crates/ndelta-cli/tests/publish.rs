//! Putting a finished output in place (council round 5: Sol M2): an output file that did not exist
//! when the run began is put in place only where nothing has taken its name meanwhile; a file
//! made there during the run is left as it was, the run fails (exit 1) and its temporary file is
//! removed. With `-f` the name is taken whatever is there, as before. The runs read NEW from a
//! pipe, so each is held after its output is prepared (its temporary file is seen) until the test
//! sends NEW.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-publish").join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn text(seed: u32, lines: u32) -> Vec<u8> {
    (0..lines).flat_map(|i| format!("the {i}th line of version {seed}, with the usual words in it\n").into_bytes()).collect()
}

/// The temporary files in `dir`.
fn temps(dir: &Path) -> Vec<String> {
    fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(".ndelta-")).collect()
}

/// `ndelta encode -q BASE - -o OUT` (and `more`), NEW not yet sent.
fn start(dir: &Path, more: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_ndelta"))
        .env_clear()
        .current_dir(dir)
        .args(["encode", "-q", "base", "-", "-o", "out"])
        .args(more)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Waits until `dir` holds `n` temporary files: the runs have prepared their output.
fn prepared(dir: &Path, n: usize) {
    let since = Instant::now();
    while temps(dir).len() < n {
        assert!(since.elapsed() < Duration::from_secs(120), "no temporary output after 120 s");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Sends NEW and waits for the run.
fn finish(mut child: Child, new: &[u8]) -> Output {
    child.stdin.take().unwrap().write_all(new).unwrap();
    child.wait_with_output().unwrap()
}

/// The delta of `new` after `dir/base`, made by a run with nothing in the way.
fn delta(dir: &Path, new: &[u8]) -> Vec<u8> {
    let o = finish(
        Command::new(env!("CARGO_BIN_EXE_ndelta"))
            .env_clear()
            .current_dir(dir)
            .args(["encode", "-q", "base", "-", "-o", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
        new,
    );
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    o.stdout
}

fn setup(name: &str) -> (PathBuf, Vec<u8>, Vec<u8>) {
    let dir = scratch(name);
    let base = text(1, 3000);
    fs::write(dir.join("base"), &base).unwrap();
    let (mut a, mut b) = (base.clone(), base);
    a.splice(5000..5000, text(2, 40));
    b.splice(9000..9000, text(3, 40));
    (dir, a, b)
}

/// A file made at the output's name after the run prepared it, without `-f`: left as it was.
#[test]
fn a_file_made_meanwhile_is_not_replaced() {
    let (dir, new, _) = setup("meanwhile");
    let run = start(&dir, &[]);
    prepared(&dir, 1);
    fs::write(dir.join("out"), b"someone else's").unwrap();
    let o = finish(run, &new);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "stderr: {err}");
    assert!(err.contains("cannot write 'out'") && err.contains("left untouched"), "stderr: {err}");
    assert_eq!(fs::read(dir.join("out")).unwrap(), b"someone else's");
    assert_eq!(temps(&dir), Vec::<String>::new());
}

/// Two runs to one new name: the first to finish takes it, the other fails and leaves it.
#[test]
fn of_two_runs_to_one_new_name_one_wins() {
    let (dir, a, b) = setup("two");
    let (delta_a, delta_b) = (delta(&dir, &a), delta(&dir, &b));
    assert_ne!(delta_a, delta_b);
    let first = start(&dir, &[]);
    let second = start(&dir, &[]);
    prepared(&dir, 2);
    let o = finish(first, &a);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    let o = finish(second, &b);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "stderr: {err}");
    assert!(err.contains("cannot write 'out'") && err.contains("left untouched"), "stderr: {err}");
    assert_eq!(fs::read(dir.join("out")).unwrap(), delta_a);
    assert_eq!(temps(&dir), Vec::<String>::new());
}

/// With `-f` a file made meanwhile is replaced, as before.
#[test]
fn forced_runs_replace_a_file_made_meanwhile() {
    let (dir, new, _) = setup("forced");
    let expected = delta(&dir, &new);
    let run = start(&dir, &["-f"]);
    prepared(&dir, 1);
    fs::write(dir.join("out"), b"someone else's").unwrap();
    let o = finish(run, &new);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(fs::read(dir.join("out")).unwrap(), expected);
    assert_eq!(temps(&dir), Vec::<String>::new());
}

/// A new name nothing takes meanwhile is written as before (also through a dangling link, whose
/// target is made).
#[test]
fn a_new_name_is_written() {
    let (dir, new, _) = setup("plain");
    let expected = delta(&dir, &new);
    let o = finish(start(&dir, &[]), &new);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(fs::read(dir.join("out")).unwrap(), expected);
    #[cfg(unix)]
    {
        fs::remove_file(dir.join("out")).unwrap();
        std::os::unix::fs::symlink("target", dir.join("out")).unwrap();
        let o = finish(start(&dir, &[]), &new);
        assert_eq!(o.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(fs::read(dir.join("target")).unwrap(), expected);
        assert!(fs::symlink_metadata(dir.join("out")).unwrap().file_type().is_symlink());
    }
    assert_eq!(temps(&dir), Vec::<String>::new());
}

/// An output named as the run's first temporary file would be (`.ndelta-PID-0.tmp`: a launcher
/// may choose that name, with the PID it starts the tool under) is written whole, not taken for a
/// file made meanwhile (council round 6: Sol L5: the run removed its finished output and failed).
#[cfg(unix)]
#[test]
fn an_output_named_as_its_temporary_file_is_written() {
    let (dir, new, _) = setup("own-name");
    fs::write(dir.join("new"), &new).unwrap();
    let expected = delta(&dir, &new);
    let o = Command::new("/bin/sh")
        .env_clear()
        .current_dir(&dir)
        .args(["-c", r#"exec "$0" encode -q base new -o ".ndelta-$$-0.tmp""#, env!("CARGO_BIN_EXE_ndelta")])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    let names = temps(&dir);
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].ends_with("-0.tmp"), "{names:?}");
    assert_eq!(fs::read(dir.join(&names[0])).unwrap(), expected);
}

/// An input given as `-`, its file redirected to stdin, is an input like a named one: where the
/// output is that file and its folder takes no temporary file, the run is refused before the file
/// is opened to be written (council round 6: Sol M1: a decode emptied the delta it was to read,
/// an encode put the delta of nothing over NEW).
#[cfg(unix)]
#[test]
fn an_input_from_stdin_is_not_written_in_place() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, new, _) = setup("stdin-input");
    fs::write(dir.join("new"), &new).unwrap();
    let expected = delta(&dir, &new);
    fs::write(dir.join("delta"), &expected).unwrap();
    let run = |args: &[&str], stdin: &str| {
        Command::new(env!("CARGO_BIN_EXE_ndelta")).env_clear().current_dir(&dir).args(args).stdin(fs::File::open(dir.join(stdin)).unwrap()).output().unwrap()
    };
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    // A user the folder's permissions do not hold (root) writes through a temporary file: nothing
    // to refuse there.
    let locked = fs::File::create(dir.join("probe")).is_err();
    let decoded = run(&["decode", "-q", "-f", "base", "-", "-o", "delta"], "delta");
    let encoded = run(&["encode", "-q", "-f", "base", "-", "-o", "new"], "new");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    if locked {
        for o in [&decoded, &encoded] {
            let err = String::from_utf8_lossy(&o.stderr);
            assert_eq!(o.status.code(), Some(1), "stderr: {err}");
            assert!(err.contains("output is also an input"), "stderr: {err}");
        }
        assert_eq!(fs::read(dir.join("delta")).unwrap(), expected);
        assert_eq!(fs::read(dir.join("new")).unwrap(), new);
    } else {
        assert_eq!(decoded.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&decoded.stderr));
        assert_eq!(encoded.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&encoded.stderr));
        assert_eq!(fs::read(dir.join("delta")).unwrap(), new);
        assert_eq!(fs::read(dir.join("new")).unwrap(), expected);
    }
    assert_eq!(temps(&dir), Vec::<String>::new());
}

/// `-` is stdin on the command line only: a `--list` item's BASE named `-` is that file, and an
/// output redirected to stdin there is no input of the item; on the command line, a file named
/// `-` beside the run is not the input read from stdin (council round 7: Sol L2: the item was
/// refused once decoded, and the command line's run refused for a file it did not read). Each
/// output is in a folder that takes no temporary file, so it is written in place.
#[cfg(unix)]
#[test]
fn a_file_named_dash_is_stdin_on_the_command_line_only() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, new, _) = setup("dash");
    let expected = delta(&dir, &new);
    fs::copy(dir.join("base"), dir.join("-")).unwrap();
    fs::write(dir.join("delta"), &expected).unwrap();
    fs::write(dir.join("list"), "-\tlocked/out\tdelta\n").unwrap();
    let locked = dir.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("out"), b"old").unwrap();
    fs::write(locked.join("other"), b"old").unwrap();
    // On the command line: a file named `-` that is OUT by another name (skipped where the file
    // system makes no hard links), stdin DELTA.
    fs::remove_file(dir.join("-")).unwrap();
    let linked = fs::hard_link(locked.join("other"), dir.join("-"));
    if let Err(e) = &linked {
        eprintln!("skipped on the command line: no hard link here ({e})");
    }
    let run = |args: &[&str], stdin: &Path| {
        Command::new(env!("CARGO_BIN_EXE_ndelta")).env_clear().current_dir(&dir).args(args).stdin(fs::File::open(stdin).unwrap()).output().unwrap()
    };
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    // A user the folder's permissions do not hold (root) writes through a temporary file: nothing
    // to refuse there.
    if fs::File::create(locked.join("probe")).is_ok() {
        eprintln!("the folder takes files (root): written through a temporary file");
    }
    let command_line = linked.is_ok().then(|| run(&["decode", "-q", "-f", "base", "-", "-o", "locked/other"], &dir.join("delta")));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    // In a list: BASE the file `-` (the base), stdin redirected from OUT.
    let _ = fs::remove_file(dir.join("-"));
    fs::copy(dir.join("base"), dir.join("-")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let listed = run(&["decode", "-q", "-f", "--list", "list"], &locked.join("out"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    for (o, how) in [(Some(&listed), "in a list"), (command_line.as_ref(), "on the command line")] {
        if let Some(o) = o {
            assert_eq!(o.status.code(), Some(0), "{how}: stderr: {}", String::from_utf8_lossy(&o.stderr));
        }
    }
    assert_eq!(fs::read(locked.join("out")).unwrap(), new);
    if command_line.is_some() {
        assert_eq!(fs::read(locked.join("other")).unwrap(), new);
    }
    assert_eq!(temps(&dir), Vec::<String>::new());
    assert_eq!(temps(&locked), Vec::<String>::new());
}

/// `--list` items whose outputs are named as other items' temporary files would be
/// (`.ndelta-PID-K.tmp`), decoded on several threads beside items with other names: each output
/// holds its own item's data. No temporary file takes the name of an output of the list (council
/// round 7: Sol M2: an item put its output over another's temporary file while that was being
/// written, which then moved it to its own name: two items' outputs swapped, both successful).
#[test]
fn list_outputs_named_as_temporary_files_keep_their_data() {
    let dir = scratch("list-temporary-names");
    let base: Vec<u8> = (0..1u32 << 16).flat_map(u32::to_le_bytes).collect();
    fs::write(dir.join("base"), &base).unwrap();
    let items = 400;
    let news: Vec<Vec<u8>> = (0..items)
        .map(|i: u32| {
            let mut new = base.clone();
            new[..4].copy_from_slice(&i.to_le_bytes());
            new
        })
        .collect();
    for (i, new) in news.iter().enumerate() {
        fs::write(dir.join(format!("delta{i}")), ndelta::encode_with(&base[..], new, ndelta::Options::level(1))).unwrap();
    }
    let mut run = Command::new(env!("CARGO_BIN_EXE_ndelta"))
        .env_clear()
        .current_dir(&dir)
        .args(["decode", "-q", "--threads", "8", "--list", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Every other item named as the temporary file of the item before it would be (one a
    // temporary file each, numbered from 0 in the order the items start).
    let outputs: Vec<String> = (0..items).map(|i| if i % 2 == 0 { format!("out{i}") } else { format!(".ndelta-{}-{}.tmp", run.id(), i - 1) }).collect();
    let list: Vec<String> = outputs.iter().enumerate().map(|(i, out)| format!("base\t{out}\tdelta{i}\n")).collect();
    run.stdin.take().unwrap().write_all(list.concat().as_bytes()).unwrap();
    let o = run.wait_with_output().unwrap();
    let wrong: Vec<&String> = outputs.iter().zip(&news).filter(|(out, new)| fs::read(dir.join(out)).ok().as_ref() != Some(*new)).map(|(out, _)| out).collect();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.code() == Some(0) && wrong.is_empty(), "exit {:?}, outputs not their items' data: {wrong:?}, stderr: {err}", o.status.code());
    fs::remove_dir_all(&dir).unwrap();
}

/// `--list` items whose outputs are links, made before the run, to the names other items'
/// temporary files would have if they were numbered (`.ndelta-PID-K.tmp`), decoded on several
/// threads beside items with other names: each output, through its link, holds its own item's
/// data (council round 8: Sol M1: an item followed its link over another item's temporary file
/// while that was being written, which then moved it to its own name: two outputs swapped, a link
/// left dangling, both items successful).
#[cfg(unix)]
#[test]
fn list_outputs_linked_to_temporary_names_keep_their_data() {
    let dir = scratch("list-linked-temporary-names");
    let base: Vec<u8> = (0..1u32 << 16).flat_map(u32::to_le_bytes).collect();
    fs::write(dir.join("base"), &base).unwrap();
    let items = 400;
    let news: Vec<Vec<u8>> = (0..items)
        .map(|i: u32| {
            let mut new = base.clone();
            new[..4].copy_from_slice(&i.to_le_bytes());
            new
        })
        .collect();
    for (i, new) in news.iter().enumerate() {
        fs::write(dir.join(format!("delta{i}")), ndelta::encode_with(&base[..], new, ndelta::Options::level(1))).unwrap();
    }
    let mut run = Command::new(env!("CARGO_BIN_EXE_ndelta"))
        .env_clear()
        .current_dir(&dir)
        .args(["decode", "-q", "--threads", "8", "--list", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Every other item's output a link to the name the item before it would have numbered (from 0
    // in the order the items start), made once the run's number is known, before it reads the list.
    let outputs: Vec<String> = (0..items).map(|i| if i % 2 == 0 { format!("out{i}") } else { format!("link{i}") }).collect();
    for i in (1..items).step_by(2) {
        std::os::unix::fs::symlink(format!(".ndelta-{}-{}.tmp", run.id(), i - 1), dir.join(format!("link{i}"))).unwrap();
    }
    let list: Vec<String> = outputs.iter().enumerate().map(|(i, out)| format!("base\t{out}\tdelta{i}\n")).collect();
    run.stdin.take().unwrap().write_all(list.concat().as_bytes()).unwrap();
    let o = run.wait_with_output().unwrap();
    let wrong: Vec<&String> = outputs.iter().zip(&news).filter(|(out, new)| fs::read(dir.join(out)).ok().as_ref() != Some(*new)).map(|(out, _)| out).collect();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.code() == Some(0) && wrong.is_empty(), "exit {:?}, outputs not their items' data: {wrong:?}, stderr: {err}", o.status.code());
    assert!((1..items).step_by(2).all(|i| fs::symlink_metadata(dir.join(format!("link{i}"))).unwrap().file_type().is_symlink()));
    fs::remove_dir_all(&dir).unwrap();
}
