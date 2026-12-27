// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
//
// SPDX-License-Identifier: MIT

//! Process-level regressions: what an early exit (signal, closed stdout)
//! leaves on disk and in the exit status. Neither is visible to unit tests.

#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};

use tempfile::TempDir;

/// Starts a scan of `root` and returns once calibration has begun, i.e. while
/// the temporary calibration directory is being filled.
fn spawn_calibrating(root: &Path) -> (Child, BufReader<ChildStdout>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_findlargedir"))
        .args(["-p", "0"])
        .arg(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.starts_with("Starting test directory calibration") {
        line.clear();
        assert_ne!(out.read_line(&mut line).unwrap(), 0, "early EOF");
    }
    (child, out)
}

fn assert_no_leftovers(root: &Path) {
    assert_eq!(
        std::fs::read_dir(root).unwrap().count(),
        0,
        "calibration files must be cleaned up"
    );
}

/// `findlargedir DIR | head` must not strand 50k files in DIR.
#[test]
fn closed_stdout_cleans_up_calibration() {
    let tmp = TempDir::new().unwrap();
    let (mut child, out) = spawn_calibrating(tmp.path());
    drop(out);
    assert_eq!(child.wait().unwrap().code(), Some(128 + libc::SIGPIPE));
    assert_no_leftovers(tmp.path());
}

/// An interrupted scan is incomplete: it cleans up and says so in its status.
#[test]
fn signals_clean_up_and_set_exit_status() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let tmp = TempDir::new().unwrap();
        let (mut child, _out) = spawn_calibrating(tmp.path());
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        // SAFETY: plain kill(2) on a child we own and have not reaped.
        assert_eq!(unsafe { libc::kill(pid, sig) }, 0);
        assert_eq!(child.wait().unwrap().code(), Some(128 + sig));
        assert_no_leftovers(tmp.path());
    }
}

/// Under `nohup` SIGHUP starts out ignored and must stay that way.
#[test]
fn inherited_sighup_ignore_is_preserved() {
    let tmp = TempDir::new().unwrap();
    let out = Command::new("sh")
        .args(["-c", "trap '' HUP; \"$0\" -p 0 \"$1\" & p=$!; sleep 0.3; kill -HUP $p; wait $p"])
        .arg(env!("CARGO_BIN_EXE_findlargedir"))
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("completed"));
}

/// Two roots on one filesystem need only one calibration.
#[test]
fn roots_on_one_filesystem_calibrate_once() {
    let (a, b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let out = Command::new(env!("CARGO_BIN_EXE_findlargedir"))
        .args(["-p", "0"])
        .args([a.path(), b.path()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.matches("Starting test directory").count(), 1, "{text}");
    assert_eq!(text.matches("completed").count(), 2, "{text}");
}
