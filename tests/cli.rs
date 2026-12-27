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
        .args(["-p", "0", "--calibrate"])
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
        .args(["-c", "trap '' HUP; \"$0\" --calibrate -p 0 \"$1\" & p=$!; sleep 0.3; kill -HUP $p; wait $p"])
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
        .args(["-p", "0", "--calibrate"])
        .args([a.path(), b.path()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.matches("Starting test directory").count(), 1, "{text}");
    assert_eq!(text.matches("completed").count(), 2, "{text}");
}

/// Creates `dir` holding `n` empty files with names of `len` characters.
fn fill(dir: &Path, n: usize, len: usize) {
    std::fs::create_dir_all(dir).unwrap();
    for i in 0..n {
        std::fs::write(dir.join(format!("{i:0len$}")), b"").unwrap();
    }
}

/// Runs a scan with small thresholds and returns its stdout.
fn scan(args: &[&str], root: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_findlargedir"))
        .args(["-p", "0", "-A", "100", "-B", "1000"])
        .args(args)
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// A size estimate over the limit (here forced by a low ratio, in the field by
/// long names) must not hide what lies below a directory that is really fine.
#[test]
fn overestimated_directory_does_not_hide_its_subtree() {
    let tmp = TempDir::new().unwrap();
    let web = tmp.path().join("web");
    fill(&web, 750, 37);
    fill(&web.join("sub/bad"), 200, 8);
    let text = scan(&["-i", "10"], tmp.path());
    assert!(text.contains("sub/bad with inode"), "{text}");
    assert!(text.contains("751.00"), "{text}");
}

/// Reading stops just past the limit even when the estimate raised no
/// suspicion; `-a` opts into the full, exact count.
#[test]
fn reading_stops_past_the_limit_unless_accurate() {
    let tmp = TempDir::new().unwrap();
    fill(&tmp.path().join("big"), 3000, 8);
    // A huge ratio estimates every directory as empty.
    let text = scan(&["-i", "1000000"], tmp.path());
    assert!(text.contains("at least "), "{text}");
    let text = scan(&["-a", "-i", "1000000"], tmp.path());
    assert!(!text.contains("at least "), "{text}");
    assert!(text.contains("3.00 k"), "{text}");
}

/// One directory reached by two paths is one offender.
#[test]
fn aliased_offender_is_reported_once() {
    let tmp = TempDir::new().unwrap();
    let big = tmp.path().join("big");
    fill(&big, 200, 8);
    std::os::unix::fs::symlink(&big, tmp.path().join("alias")).unwrap();
    let text = scan(&["-f", "-i", "1000000"], tmp.path());
    assert_eq!(text.matches("Found directory").count(), 1, "{text}");
    assert!(text.contains("1 further path"), "{text}");
}

/// On filesystems with a verified built-in ratio a scan writes nothing unless
/// calibration is asked for, directly or through one of its options.
#[test]
fn known_filesystems_calibrate_only_on_request() {
    let tmp = TempDir::new().unwrap();
    let text = scan(&[], tmp.path());
    let known = ["ext2/3/4", "xfs", "btrfs", "tmpfs", "apfs", "overlayfs"];
    if !known.iter().any(|fs| text.contains(&format!("filesystem {fs}\n"))) {
        return; // no built-in ratio: always calibrated
    }
    assert!(!text.contains("Starting test directory"), "{text}");
    assert!(text.contains("built-in ratio"), "{text}");
    for args in [&["--calibrate"][..], &["-n", "12"]] {
        let text = scan(args, tmp.path());
        assert!(text.contains("Starting test directory"), "{text}");
    }
}

/// Kernel pseudo-filesystems are never calibrated, not even on request: a
/// `mkdir` in cgroupfs creates a cgroup, and cleanup can't remove it.
#[cfg(target_os = "linux")]
#[test]
fn pseudo_filesystems_are_never_calibrated() {
    for args in [&[][..], &["--calibrate"]] {
        let text = scan(args, Path::new("/proc/self/fdinfo"));
        assert!(text.contains("completed"), "{text}");
        assert!(!text.contains("Starting test directory"), "{text}");
        assert!(!text.contains("cannot calibrate"), "{text}");
    }
}

/// A `-t` directory unusable for any of the roots is refused before the first
/// one is scanned, not hours later.
#[test]
fn calibration_path_is_checked_for_every_root_up_front() {
    let tmp = TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_findlargedir"))
        .args(["-p", "0", "-t"])
        .arg(tmp.path())
        .args([tmp.path(), Path::new("/dev")])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("Started analysis"), "{text}");
}

/// Following symlinks, one that leads nowhere is not an unexamined directory.
#[test]
fn dangling_symlinks_are_not_errors() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("file"), b"").unwrap();
    for (name, target) in
        [("gone", "/nonexistent/x"), ("self", "self"), ("under", "file/x")]
    {
        std::os::unix::fs::symlink(target, tmp.path().join(name)).unwrap();
    }
    let text = scan(&["-f", "-i", "47"], tmp.path());
    assert!(!text.contains("could not be fully examined"), "{text}");
}
