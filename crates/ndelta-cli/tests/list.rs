//! `ndelta decode --list`: many items in one process, every one tried.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// An empty directory for `name` under cargo's test scratch space.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Three items (base, delta, output, expected) in `dir`, and the list naming them.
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
        list += &[&paths[0], &paths[1], &paths[2]].map(|p| p.display().to_string()).join("\t");
        list.push('\n');
        items.push(paths);
    }
    (items, list)
}

fn ndelta(args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ndelta"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.unwrap_or("").as_bytes()).unwrap();
    child.wait_with_output().unwrap()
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
        let done = ndelta(&["decode", "--threads", threads, "--list", list_path.to_str().unwrap()], None);
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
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
    let done = ndelta(&["decode", "--list", list_path.to_str().unwrap()], None);
    assert!(!done.status.success());
    let stderr = String::from_utf8_lossy(&done.stderr);
    assert!(stderr.starts_with(&format!("2: {}: ", items[1][1].display())), "{stderr}");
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
    let done = ndelta(&["decode", "--list", list_path.to_str().unwrap()], None);
    assert!(!done.status.success());
    let stderr = String::from_utf8_lossy(&done.stderr);
    assert!(stderr.starts_with(&format!("1: {}: ", items[0][0].display())), "{stderr}");
    assert!(stderr.contains("1 of 3 items failed"), "{stderr}");
    assert!(!items[0][2].exists() && decoded(&items[1]) && decoded(&items[2]));
}

#[test]
fn the_list_can_come_from_stdin() {
    let dir = scratch("list-stdin");
    let (items, list) = items(&dir);
    let done = ndelta(&["decode", "--list", "-"], Some(&list));
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    assert!(items.iter().all(decoded));
}
