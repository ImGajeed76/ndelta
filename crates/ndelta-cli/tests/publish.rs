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
    assert!(err.contains("cannot write 'out'") && err.contains("left as it was"), "stderr: {err}");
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
    assert!(err.contains("cannot write 'out'") && err.contains("left as it was"), "stderr: {err}");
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
            assert!(err.contains("it is also an input"), "stderr: {err}");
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
