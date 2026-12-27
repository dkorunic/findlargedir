// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
//
// SPDX-License-Identifier: MIT

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use ahash::AHashSet;
use anyhow::{Context, Error, Result};
use fdlimit::{Outcome, raise_fd_limit};
use fs_err as fs;
use indicatif::{HumanDuration, ProgressBar};

mod args;
mod calibrate;
mod compat;
mod interrupt;
mod progress;
mod walk;

use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// Parses arguments, installs signal handlers, then for each unique path
/// calibrates the size-to-inode ratio (unless one is supplied) and runs the
/// parallel scan, printing flagged directories as it goes.
fn main() -> Result<ExitCode, Error> {
    let args = Arc::new(args::Args::parse());

    // A non-strict ordering makes the yellow-alert branch unreachable.
    if args.alert_threshold >= args.blacklist_threshold {
        anyhow::bail!(
            "alert threshold ({}) must be less than blacklist threshold ({})",
            args.alert_threshold,
            args.blacklist_threshold
        );
    }

    if let Some(w) = args::ignored_calibration_warning(&args) {
        eprintln!("findlargedir: {w}");
    }

    let shutdown_walk = Arc::new(AtomicBool::new(false));
    interrupt::setup_interrupt_handler(&shutdown_walk)?;

    // Honor the requested thread count, but warn past the core count.
    let available =
        thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    if let Some(w) = args::oversubscription_warning(args.threads, available) {
        eprintln!("findlargedir: {w}");
    }

    outln!("Using {} threads for scanning", args.threads);

    // The walk holds one open directory fd per worker, and -a re-reads large
    // directories; raise the ceiling on platforms with small defaults.
    if let Ok(Outcome::LimitRaised { to: x, .. }) = raise_fd_limit() {
        outln!("Maximum number of file descriptors available: {x}");
    }

    // Built once, shared across every search root.
    let skip_path_set: AHashSet<PathBuf> =
        args.skip_path.iter().cloned().collect();

    // One per run, so roots sharing a filesystem calibrate it once.
    let calibrator = calibrate::Calibrator::new(&args, &shutdown_walk);

    'paths: for (path, path_metadata) in &scan_roots(&args)? {
        outln!(
            "Started analysis for path {}, filesystem {}",
            path.display(),
            calibrate::fs_type_name(path)
        );

        let calibration =
            resolve_calibration(path, path_metadata, &calibrator, &args);

        // Don't start a walk if calibration was interrupted.
        if shutdown_walk.load(Ordering::Relaxed) {
            outln!("Requested program exit, stopping scan...");
            break 'paths;
        }

        let start = Instant::now();

        // parallel_search owns the scan spinner so it can pause it while a
        // crossed filesystem is calibrated mid-walk.
        let dir_count = walk::parallel_search(
            path,
            path_metadata,
            calibration,
            &calibrator,
            &shutdown_walk,
            &args,
            &skip_path_set,
        );

        if shutdown_walk.load(Ordering::Relaxed) {
            outln!("Requested program exit, stopping scan...");
            break 'paths;
        }

        outln!(
            "Scanning path {} completed. Directories scanned: {}, Time elapsed: {}",
            path.display(),
            dir_count,
            HumanDuration(start.elapsed())
        );
    }

    Ok(ExitCode::from(interrupt::exit_status()))
}

/// The roots to scan with their metadata, minus those an earlier one covers.
/// Settled before any scan starts, so bad input doesn't surface hours in.
///
/// # Errors
/// Fails on bad user input: an unreadable root, or a `-t` dir that is unreadable
/// or can't stand in for every root (see [`check_calibration_path`]).
fn scan_roots(
    args: &args::Args,
) -> Result<Vec<(&Path, std::fs::Metadata)>, Error> {
    let dev_of = |p: &Path| fs::metadata(p).ok().map(|m| compat::dev(&m));
    let mut covered: Vec<PathBuf> = Vec::with_capacity(args.path.len());
    let mut roots = Vec::with_capacity(args.path.len());

    for path in &args.path {
        // Canonicalize so symlinked aliases of one directory scan once; on
        // failure (permissions, broken links) the normalised path still
        // dedupes.
        let canonical =
            fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if is_subsumed(&covered, &canonical, args.one_filesystem, dev_of) {
            outln!(
                "Path {} is covered by an earlier path, skipping",
                path.display()
            );
            continue;
        }
        covered.push(canonical);

        let metadata = fs::metadata(path)
            .context("Unable to retrieve top search directory metadata")?;
        // With `-i` the `-t` dir is never used, so there is nothing to check.
        if args.size_inode_ratio == 0
            && let Some(cal_path) = &args.calibration_path
        {
            check_calibration_path(cal_path, path, &metadata)?;
        }
        roots.push((path.as_path(), metadata));
    }

    Ok(roots)
}

/// Refuses a `-t` dir on another device than `root`: that would fit the wrong
/// filesystem, and the misfitted ratio would drive skip-subtree decisions.
fn check_calibration_path(
    cal_path: &Path,
    root: &Path,
    root_metadata: &std::fs::Metadata,
) -> Result<(), Error> {
    let cal_metadata = fs::metadata(cal_path).context(
        "Unable to retrieve user-specified calibration directory metadata",
    )?;
    if compat::dev(&cal_metadata) != compat::dev(root_metadata) {
        anyhow::bail!(
            "calibration directory {} is on a different filesystem than {}; \
             use a directory on the same filesystem or omit -t",
            cal_path.display(),
            root.display()
        );
    }
    Ok(())
}

/// Whether scanning an earlier root already covered `canon`, i.e. it is inside
/// (or equal to) one. `Path::starts_with` is component-aware, so `/a/b` matches
/// root `/a` but `/ab` does not. Under `one_fs` a walk stops at mount points,
/// so every directory from the root down to `canon` must share its device:
/// `/home` on its own mount is not covered by `/`.
fn is_subsumed(
    visited: &[PathBuf],
    canon: &Path,
    one_fs: bool,
    dev_of: impl Fn(&Path) -> Option<u64>,
) -> bool {
    visited.iter().any(|root| {
        canon.starts_with(root)
            && (!one_fs || {
                let root_dev = dev_of(root);
                root_dev.is_some()
                    && canon
                        .ancestors()
                        .take_while(|a| a != root)
                        .all(|a| dev_of(a) == root_dev)
            })
    })
}

/// Resolves the calibration for `path`'s filesystem, in priority order: a fixed
/// `-i` ratio, else the built-in one for a well-known filesystem (neither writes
/// any files), else calibration in the `-t` dir if given or a temp dir at the
/// search root. Asking for calibration overrides the built-in. A directory that can't be calibrated
/// degrades to a built-in ratio (see [`calibrate::Calibrator`]) rather than
/// aborting the run.
fn resolve_calibration(
    path: &Path,
    path_metadata: &std::fs::Metadata,
    calibrator: &calibrate::Calibrator,
    args: &args::Args,
) -> calibrate::Calibration {
    let cal_dir = args.calibration_path.as_deref().unwrap_or(path);

    calibrator.retry_failed();
    calibrator.resolve(
        compat::dev(path_metadata),
        cal_dir,
        &ProgressBar::hidden(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use tempfile::TempDir;

    use super::{is_subsumed, resolve_calibration, scan_roots};
    use crate::args;
    use crate::calibrate::{Calibration, Calibrator};

    mod is_subsumed {
        use std::path::{Path, PathBuf};

        use super::is_subsumed;

        #[allow(clippy::unnecessary_wraps)]
        fn one_dev(_: &Path) -> Option<u64> {
            Some(1)
        }

        /// `/a/mnt` is its own mount: a one-filesystem scan of `/a` stopped
        /// there, so it (and anything below, even a mount back onto the first
        /// device) still needs scanning. Crossing scans did cover it.
        #[test]
        fn nested_mount_is_not_subsumed_under_one_fs() {
            let v = vec![PathBuf::from("/a")];
            let dev = |p: &Path| Some(u64::from(p == Path::new("/a/mnt")));
            for p in ["/a/mnt", "/a/mnt/back"] {
                assert!(!is_subsumed(&v, Path::new(p), true, dev), "{p}");
                assert!(is_subsumed(&v, Path::new(p), false, dev), "{p}");
            }
        }

        /// A root equal to or nested inside a scanned one is subsumed.
        #[test]
        fn equal_and_nested_are_subsumed() {
            let v = vec![PathBuf::from("/a")];
            assert!(is_subsumed(&v, Path::new("/a"), true, one_dev));
            assert!(is_subsumed(&v, Path::new("/a/b/c"), true, one_dev));
        }

        /// `/` as a scanned root subsumes everything below it.
        #[test]
        fn fs_root_subsumes_everything() {
            let v = vec![PathBuf::from("/")];
            assert!(is_subsumed(&v, Path::new("/home"), true, one_dev));
        }

        /// Component-aware matching: `/ab` is not under `/a`, and an empty
        /// history subsumes nothing.
        #[test]
        fn prefix_strings_do_not_subsume() {
            let v = vec![PathBuf::from("/a")];
            assert!(!is_subsumed(&v, Path::new("/ab"), true, one_dev));
            assert!(!is_subsumed(&v, Path::new("/b"), true, one_dev));
            assert!(!is_subsumed(&[], Path::new("/a"), true, one_dev));
        }
    }

    fn base_args() -> args::Args {
        args::Args {
            calibrate: true,
            calibration_count: 100,
            calibration_name_length: crate::calibrate::DEFAULT_NAME_LEN,
            threads: 2,
            updates: 0,
            alert_threshold: 10_000,
            blacklist_threshold: 100_000,
            one_filesystem: false,
            follow_symlinks: false,
            accurate: false,
            size_inode_ratio: 0,
            calibration_path: None,
            skip_path: vec![],
            path: vec![],
        }
    }

    mod resolve_calibration {
        use super::*;

        fn resolve(
            root: &std::path::Path,
            meta: &std::fs::Metadata,
            a: &args::Args,
        ) -> Calibration {
            let stop = AtomicBool::new(false);
            resolve_calibration(root, meta, &Calibrator::new(a, &stop), a)
        }

        /// A calibration target that can't hold a temp dir (here: `-t` naming
        /// a regular file) degrades to the fallback instead of a bogus fit.
        #[test]
        fn uncreatable_temp_dir_is_not_fatal() {
            let tmp = TempDir::new().unwrap();
            let file = tmp.path().join("not-a-dir");
            std::fs::write(&file, b"x").unwrap();
            let meta = std::fs::metadata(tmp.path()).unwrap();

            let mut a = base_args();
            a.calibration_path = Some(file);
            assert_eq!(resolve(tmp.path(), &meta, &a).overhead, 0);
        }

        /// A `-t` directory that can't be read at all is bad user input and
        /// stays fatal rather than silently degrading.
        #[test]
        fn unreadable_t_dir_is_fatal() {
            let tmp = TempDir::new().unwrap();
            let mut a = base_args();
            a.path = vec![tmp.path().to_path_buf()];
            assert_eq!(scan_roots(&a).unwrap().len(), 1);
            a.calibration_path = Some(tmp.path().join("missing"));
            assert!(scan_roots(&a).is_err());
        }

        /// The `-i` fixed ratio short-circuits before any filesystem touch.
        #[test]
        fn fixed_ratio_short_circuits() {
            let tmp = TempDir::new().unwrap();
            let meta = std::fs::metadata(tmp.path()).unwrap();
            let mut a = base_args();
            a.size_inode_ratio = 33;
            let cal = resolve(tmp.path(), &meta, &a);
            assert_eq!(
                cal,
                Calibration { per_entry: 33, overhead: 0, name_len: 0 }
            );
            assert_eq!(
                std::fs::read_dir(tmp.path()).unwrap().count(),
                0,
                "fixed ratio must not create calibration files"
            );
        }
    }
}
