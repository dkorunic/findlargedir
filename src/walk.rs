// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
//
// SPDX-License-Identifier: MIT

use std::fs::Metadata;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ahash::AHashSet;
use human_format::Formatter;
use indicatif::{HumanBytes, ProgressBar};
use owo_colors::OwoColorize;

use crate::args::Args;
use crate::calibrate::{self, Calibration, Calibrator};
use crate::{outln, progress};

mod engine;

thread_local! {
    static FORMATTER: Formatter = Formatter::new();
}

/// Entry-count estimate above which a directory is flagged (yellow).
pub const ALERT_COUNT: u64 = 10_000;

/// Entry-count estimate above which a directory is flagged (red) and its
/// subtree skipped.
pub const BLACKLIST_COUNT: u64 = 100_000;

/// Default seconds between progress updates.
pub const STATUS_SECONDS: u64 = 20;

/// A directory is refused unread only when its size suggests more than this many
/// times the blacklist threshold. Below that the estimate is too coarse to
/// condemn a whole subtree (name length alone moves it by ±50%), so it is opened
/// and read up to the threshold instead.
const UNREAD_FACTOR: u64 = 10;

/// State of one scan root shared by the walk's callbacks.
struct ScanContext<'a> {
    root_dev: u64,
    root: Calibration,
    calibrator: &'a Calibrator<'a>,
    // Clone of the scan spinner, paused while a foreign fs is calibrated.
    scan_pb: ProgressBar,
    /// Offenders printed so far, as (dev, ino, size). Size guards against
    /// overlayfs handing out one inode number twice.
    reported: Mutex<AHashSet<(u64, u64, u64)>>,
    /// Further paths to a directory in `reported`.
    aliases: AtomicU64,
}

impl<'a> ScanContext<'a> {
    fn new(
        root_dev: u64,
        root: Calibration,
        calibrator: &'a Calibrator<'a>,
        scan_pb: ProgressBar,
    ) -> Self {
        Self {
            root_dev,
            root,
            calibrator,
            scan_pb,
            reported: Mutex::default(),
            aliases: AtomicU64::new(0),
        }
    }

    /// Calibration for a directory's filesystem, since per-entry geometry
    /// differs per fs. The scan-root fs uses the up-front `root` with no locking
    /// (the common path); others are crossed only when `--one-filesystem` is
    /// off.
    fn resolve(&self, dev: u64, sample_path: &Path) -> Calibration {
        if dev == self.root_dev {
            return self.root;
        }
        self.calibrator.resolve(dev, sample_path, &self.scan_pb)
    }

    /// Entry count suggested by the directory's size, `None` where flagging is
    /// disabled (interrupted or degenerate calibration).
    /// `mean_name_len` refines it once names were read, 0 otherwise.
    fn estimate(
        &self,
        info: &engine::DirInfo,
        mean_name_len: u64,
    ) -> Option<u64> {
        let mut cal = self.resolve(info.dev, info.path);
        if mean_name_len > 0 {
            cal = cal.for_names(info.path, mean_name_len);
        }
        info.size.saturating_sub(cal.overhead).checked_div(cal.per_entry)
    }

    /// Whether this is the first path to reach the directory; bind mounts and
    /// followed symlinks lead to one more than once.
    fn first_report(&self, info: &engine::DirInfo) -> bool {
        let key = (info.dev, info.ino, info.size);
        let first = self.reported.lock().unwrap().insert(key);
        if !first {
            self.aliases.fetch_add(1, Ordering::Relaxed);
        }
        first
    }
}

/// Walks `path` in parallel and returns the number of directories analyzed.
/// Each descended directory is flagged on its live entry count, read up to the
/// blacklist threshold (in full with `-a`); one whose *estimated* count exceeds
/// that by [`UNREAD_FACTOR`] is skipped unread and reported from the estimate. The walk stops early once `shutdown_walk` is set.
pub fn parallel_search(
    path: &Path,
    path_metadata: &Metadata,
    calibration: Calibration,
    calibrator: &Calibrator,
    shutdown_walk: &AtomicBool,
    args: &Args,
    skip_path: &AHashSet<PathBuf>,
) -> u64 {
    let dir_count = Arc::new(AtomicU64::new(0));

    let scan_pb = progress::new_spinner(format!(
        "Scanning path {} in progress...",
        path.display()
    ));

    // Periodic progress on a dedicated thread. The channel doubles as a stop
    // signal: dropping the sender after the walk wakes the thread immediately
    // (via `Disconnected`), so it never lingers printing a stale count into a
    // later scan root.
    let progress = (args.updates > 0).then(|| {
        let dir_count = dir_count.clone();
        let sleep_delay = args.updates;
        let (tx, rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            while matches!(
                rx.recv_timeout(Duration::from_secs(sleep_delay)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                let count = dir_count.load(Ordering::Relaxed);
                outln!(
                    "Processed {} directories so far, next update in {} seconds",
                    count.to_string().green(),
                    sleep_delay
                );
            }
        });
        (tx, handle)
    });

    let cx = ScanContext::new(
        crate::compat::dev(path_metadata),
        calibration,
        calibrator,
        scan_pb.clone(),
    );
    let classify = |info: &engine::DirInfo| {
        classify_dir(info, &cx, args, skip_path, &dir_count)
    };
    let report = |info: &engine::DirInfo, seen: &engine::Listing| {
        report_dir(info, &cx, seen, args);
    };

    let stats = engine::WalkStats::default();
    engine::walk_dirs(
        path,
        args.threads,
        args.follow_symlinks,
        shutdown_walk,
        &stats,
        classify,
        report,
    );

    // Stop and join the progress thread before returning.
    if let Some((tx, handle)) = progress {
        drop(tx);
        let _ = handle.join();
    }

    scan_pb.finish_with_message("Done.");

    // Dropped or under-counted directories mean under-scanning; surface them
    // rather than staying silent. Loops get their own line: they are not
    // failures, but invisible ones (and duplicate-inode false positives)
    // would silently skip real subtrees.
    let stat_errors = stats.stat_errors.load(Ordering::Relaxed);
    let open_errors = stats.open_errors.load(Ordering::Relaxed);
    let read_errors = stats.read_errors.load(Ordering::Relaxed);
    let dropped = stat_errors + open_errors + read_errors;
    if dropped > 0 {
        outln!(
            "Note: {dropped} directories could not be fully examined \
             ({stat_errors} stat failures, {open_errors} open failures, \
             {read_errors} read failures mid-enumeration; permissions or \
             races), their subtrees were skipped or under-counted"
        );
    }
    let loop_hits = stats.loop_hits.load(Ordering::Relaxed);
    if loop_hits > 0 {
        outln!(
            "Note: {loop_hits} filesystem loops detected (bind mounts or \
             symlink cycles), cyclic paths were skipped"
        );
    }

    let aliases = cx.aliases.load(Ordering::Relaxed);
    if aliases > 0 {
        outln!(
            "Note: {aliases} further path(s) to directories reported above \
             omitted (bind mounts or symlinks)"
        );
    }

    dir_count.load(Ordering::Relaxed)
}

/// Decides, from a single `stat` and before reading, whether to descend a
/// directory and how far to read it. Only an estimate beyond [`UNREAD_FACTOR`]
/// times the blacklist threshold skips a subtree unread: opening a directory
/// that large is the cost we refuse to pay. Everything else descends, reading
/// stops past the threshold, and [`report_dir`] judges what was counted. That
/// bound also covers filesystems without a ratio. `-a` lifts it, and gets a
/// skipped directory counted via the walk's leaf (`O_NOFOLLOW`, so a mid-scan
/// swap to a symlink errors out instead of counting the wrong tree).
fn classify_dir(
    info: &engine::DirInfo,
    cx: &ScanContext,
    args: &Args,
    skip_path: &AHashSet<PathBuf>,
    dir_count: &AtomicU64,
) -> engine::Decision {
    let full_path = info.path;

    // User-excluded dirs, typically virtual filesystems (/proc, /sys, /dev).
    if !skip_path.is_empty() && skip_path.contains(full_path) {
        outln!(
            "Skipping further scan at {} as requested",
            full_path.display()
        );

        return engine::Decision::Skip;
    }

    // Don't cross mount points when confined to one filesystem.
    if args.one_filesystem && info.dev != cx.root_dev {
        outln!(
            "Identified filesystem boundary at {}, filesystem {}, skipping (use -m/--cross-filesystem to cross)",
            full_path.display(),
            calibrate::fs_type_name(full_path)
        );

        return engine::Decision::Skip;
    }

    // Counts only directories that survive every filter above.
    dir_count.fetch_add(1, Ordering::Relaxed);

    // After the boundary check, so we never calibrate a fs we'd skip.
    let unread_above = args.blacklist_threshold.saturating_mul(UNREAD_FACTOR);
    if let Some(approx_files) =
        cx.estimate(info, 0).filter(|&n| n > unread_above)
    {
        let count = if args.accurate {
            match info.count_entries() {
                Ok(n) => Count::Exact(n),
                Err(e) => {
                    outln!(
                        "Warning: unable to get exact count for {}, using estimate: {e}",
                        full_path.display()
                    );
                    Count::Estimate(approx_files)
                }
            }
        } else {
            Count::Estimate(approx_files)
        };
        if cx.first_report(info) {
            print_offender(info, count, true);
        }

        return engine::Decision::Skip;
    }

    let limit =
        if args.accurate { u64::MAX } else { args.blacklist_threshold };
    engine::Decision::Descend { limit }
}

/// Severity of a directory's entry count against the thresholds, or `None` when
/// it clears both. Both comparisons are strictly `>`, so a count equal to a
/// threshold does not trip it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tier {
    Alert,
    Blacklist,
}

fn offender_tier(count: u64, alert: u64, blacklist: u64) -> Option<Tier> {
    if count > blacklist {
        Some(Tier::Blacklist)
    } else if count > alert {
        Some(Tier::Alert)
    } else {
        None
    }
}

/// How well a directory's entry count is known, so a report never passes off
/// one kind for another.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Count {
    Exact(u64),
    /// Enumeration stopped at the limit, was interrupted or failed part-way.
    /// `by_size` is the size-based estimate where it says more than `seen`.
    AtLeast {
        seen: u64,
        by_size: Option<u64>,
    },
    /// Derived from the directory's size; off in either direction. Names longer
    /// than calibrated ones or past deletions inflate it, shorter names deflate.
    Estimate(u64),
}

/// Reports a descended directory on its live entry count, harvested for free
/// from the enumeration the walk already performs. Red above the blacklist
/// threshold, yellow above the alert threshold, silent below. Judging the tier
/// on what was counted rather than the estimate is what stops size-inflated
/// directories — e.g. ones whose blocks never shrank after deletions — from
/// raising false alarms.
fn report_dir(
    info: &engine::DirInfo,
    cx: &ScanContext,
    seen: &engine::Listing,
    args: &Args,
) {
    let entries = seen.entries;
    let Some(tier) =
        offender_tier(entries, args.alert_threshold, args.blacklist_threshold)
    else {
        return;
    };
    if !cx.first_report(info) {
        return;
    }
    let count = if seen.is_complete() {
        Count::Exact(entries)
    } else {
        let by_size =
            cx.estimate(info, seen.mean_name_len()).filter(|&n| n > entries);
        Count::AtLeast { seen: entries, by_size }
    };
    print_offender(info, count, tier == Tier::Blacklist);
}

/// Prints a flagged directory, coloured red for a blacklist hit or yellow for
/// an alert.
fn print_offender(info: &engine::DirInfo, count: Count, red: bool) {
    outln!(
        "Found directory {} with inode number {}, inode size {} and {}",
        info.path.display(),
        info.ino,
        HumanBytes(info.size),
        describe_count(count, red)
    );
}

#[allow(clippy::cast_precision_loss)]
fn describe_count(count: Count, red: bool) -> String {
    let human = |n: u64| FORMATTER.with(|f| f.format(n as f64));
    let paint = |n: u64| {
        let text = human(n);
        if red { text.red().to_string() } else { text.yellow().to_string() }
    };
    match count {
        Count::Exact(n) => format!("{} files", paint(n)),
        Count::AtLeast { seen, by_size: Some(n) } => {
            format!(
                "at least {} files (about {} by size)",
                paint(seen),
                human(n)
            )
        }
        Count::AtLeast { seen, by_size: None } => {
            format!("at least {} files (not read in full)", paint(seen))
        }
        Count::Estimate(n) => {
            format!("{} files (size-based estimate)", paint(n))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use ahash::AHashSet;
    use tempfile::TempDir;

    use super::{ScanContext, classify_dir, engine, parallel_search};
    use crate::args::Args;
    use crate::calibrate::{Calibration, Calibrator};

    fn make_args(alert: u64, blacklist: u64, one_fs: bool) -> Arc<Args> {
        Arc::new(Args {
            alert_threshold: alert,
            blacklist_threshold: blacklist,
            one_filesystem: one_fs,
            threads: 2,
            updates: 0,
            follow_symlinks: false,
            accurate: false,
            calibrate: true,
            calibration_count: 100,
            calibration_name_length: crate::calibrate::DEFAULT_NAME_LEN,
            size_inode_ratio: 0,
            calibration_path: None,
            skip_path: vec![],
            path: vec![],
        })
    }

    fn no_shutdown() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// The scan-root filesystem uses the up-front calibration as is.
    #[test]
    fn root_device_is_not_recalibrated() {
        let args = make_args(10_000, 100_000, false);
        let sd = no_shutdown();
        let calibrator = Calibrator::new(&args, &sd);
        let root = Calibration { per_entry: 42, overhead: 9, name_len: 0 };
        let cx = ScanContext::new(
            7,
            root,
            &calibrator,
            indicatif::ProgressBar::hidden(),
        );
        assert_eq!(cx.resolve(7, Path::new("/nonexistent")), root);
    }

    /// Partial and estimated counts must never read like exact ones.
    #[test]
    fn inexact_counts_are_labelled() {
        use super::{Count, describe_count};

        assert!(describe_count(Count::Exact(5), true).ends_with(" files"));
        for by_size in [None, Some(9)] {
            let text =
                describe_count(Count::AtLeast { seen: 5, by_size }, true);
            assert!(text.starts_with("at least "), "{text}");
        }
        assert!(
            describe_count(Count::Estimate(5), true)
                .ends_with("(size-based estimate)")
        );
    }

    mod offender_tier {
        use super::super::{Tier, offender_tier};

        /// A count clearing the alert threshold is silent — this is what
        /// suppresses false alarms once the exact count replaces the estimate.
        #[test]
        fn below_alert_is_silent() {
            assert_eq!(offender_tier(7_722, 10_000, 100_000), None);
        }

        /// Both thresholds are exclusive: a count equal to either does not trip.
        #[test]
        fn thresholds_are_exclusive() {
            assert_eq!(offender_tier(10_000, 10_000, 100_000), None);
            assert_eq!(
                offender_tier(100_000, 10_000, 100_000),
                Some(Tier::Alert)
            );
        }

        /// Between the thresholds → alert; strictly above blacklist → blacklist.
        #[test]
        fn alert_and_blacklist_bands() {
            assert_eq!(
                offender_tier(10_001, 10_000, 100_000),
                Some(Tier::Alert)
            );
            assert_eq!(
                offender_tier(100_001, 10_000, 100_000),
                Some(Tier::Blacklist)
            );
        }
    }

    mod classify_dir {
        use super::*;

        fn cal(per_entry: u64, overhead: u64) -> Calibration {
            Calibration { per_entry, overhead, name_len: 0 }
        }

        /// A single-filesystem `ScanContext`: `resolve` returns `root` for the
        /// scan-root device and never calibrates, which is all these tests need
        /// (per-filesystem calibration is covered in `mod cal_context`).
        fn ctx<'a>(
            root_dev: u64,
            root: Calibration,
            calibrator: &'a Calibrator<'a>,
        ) -> ScanContext<'a> {
            ScanContext::new(
                root_dev,
                root,
                calibrator,
                indicatif::ProgressBar::hidden(),
            )
        }

        /// Most classify tests never take the accurate branch, so the counter
        /// is never invoked; a stub satisfies the field.
        // The Result signature is forced by DirInfo's dyn Fn field.
        #[allow(clippy::unnecessary_wraps)]
        fn stub_count(_: &Path) -> std::io::Result<u64> {
            Ok(0)
        }

        /// Counts like the production leaf: via an actual directory read.
        // The Result signature is forced by DirInfo's dyn Fn field.
        #[allow(clippy::unnecessary_wraps)]
        fn real_count(p: &Path) -> std::io::Result<u64> {
            Ok(std::fs::read_dir(p)?.count() as u64)
        }

        /// Overhead is subtracted before dividing: a directory whose *raw* size
        /// would blacklist is not skipped once the fixed overhead is removed.
        /// Guards against dropping the subtraction or using the wrong field.
        #[test]
        fn overhead_is_subtracted_before_dividing() {
            // per_entry=1, blacklist=100, so unread above 1000.
            // (1050-1000)/1 = 50 → Descend; raw 1050 would Skip.
            let args = make_args(u64::MAX, 100, false);
            let sd = no_shutdown();
            let count = AtomicU64::new(0);
            let info = engine::DirInfo {
                path: Path::new("/d"),
                dev: 0,
                ino: 0,
                size: 1050,
                count: &stub_count,
            };
            let d = classify_dir(
                &info,
                &ctx(0, cal(1, 1000), &Calibrator::new(&args, &sd)),
                &args,
                &AHashSet::new(),
                &count,
            );
            assert!(matches!(d, engine::Decision::Descend { .. }));
            assert_eq!(count.load(Ordering::Relaxed), 1);
        }

        /// Overhead larger than the size saturates to 0 — no underflow panic,
        /// nothing flagged.
        #[test]
        fn overhead_exceeding_size_saturates_to_zero() {
            let args = make_args(0, 100, false);
            let sd = no_shutdown();
            let count = AtomicU64::new(0);
            let info = engine::DirInfo {
                path: Path::new("/d"),
                dev: 0,
                ino: 0,
                size: 5000,
                count: &stub_count,
            };
            let d = classify_dir(
                &info,
                &ctx(0, cal(1, u64::MAX), &Calibrator::new(&args, &sd)),
                &args,
                &AHashSet::new(),
                &count,
            );
            assert!(matches!(d, engine::Decision::Descend { .. }));
            assert_eq!(count.load(Ordering::Relaxed), 1);
        }

        /// Only an estimate strictly above `UNREAD_FACTOR` times the threshold
        /// skips a subtree unread. Anything below is read up to the threshold.
        #[test]
        fn only_far_larger_estimates_skip_unread() {
            let args = make_args(u64::MAX, 100, false);
            let sd = no_shutdown();
            let skip = AHashSet::new();
            let eq = AtomicU64::new(0);
            let at_eq = engine::DirInfo {
                path: Path::new("/d"),
                dev: 0,
                ino: 0,
                size: 1000,
                count: &stub_count,
            };
            assert!(matches!(
                classify_dir(
                    &at_eq,
                    &ctx(0, cal(1, 0), &Calibrator::new(&args, &sd)),
                    &args,
                    &skip,
                    &eq
                ),
                engine::Decision::Descend { limit: 100 }
            ));
            let above = AtomicU64::new(0);
            let at_gt = engine::DirInfo {
                path: Path::new("/d"),
                dev: 0,
                ino: 0,
                size: 1001,
                count: &stub_count,
            };
            assert!(matches!(
                classify_dir(
                    &at_gt,
                    &ctx(0, cal(1, 0), &Calibrator::new(&args, &sd)),
                    &args,
                    &skip,
                    &above
                ),
                engine::Decision::Skip
            ));
        }

        /// A listed skip path is skipped and not counted.
        #[test]
        fn skip_path_returns_skip_uncounted() {
            let args = make_args(u64::MAX, u64::MAX, false);
            let sd = no_shutdown();
            let p = std::path::PathBuf::from("/skip/me");
            let mut skip = AHashSet::new();
            skip.insert(p.clone());
            let count = AtomicU64::new(0);
            let info = engine::DirInfo {
                path: &p,
                dev: 0,
                ino: 0,
                size: 9999,
                count: &stub_count,
            };
            let d = classify_dir(
                &info,
                &ctx(0, cal(1, 0), &Calibrator::new(&args, &sd)),
                &args,
                &skip,
                &count,
            );
            assert!(matches!(d, engine::Decision::Skip));
            assert_eq!(count.load(Ordering::Relaxed), 0);
        }

        /// Under one-filesystem, a directory on a different device than the
        /// root is skipped, not counted, and — crucially — not calibrated (no
        /// files are ever written to it).
        #[test]
        fn foreign_device_skipped_uncounted_under_one_fs() {
            let args = make_args(u64::MAX, u64::MAX, true);
            let sd = no_shutdown();
            let calibrator = Calibrator::new(&args, &sd);
            let cx = ctx(1, cal(1, 0), &calibrator);
            let count = AtomicU64::new(0);
            let mnt = TempDir::new().unwrap();
            let before = std::fs::metadata(mnt.path()).unwrap().modified();
            let info = engine::DirInfo {
                path: mnt.path(),
                dev: 99,
                ino: 0,
                size: 9999,
                count: &stub_count,
            };
            let d = classify_dir(&info, &cx, &args, &AHashSet::new(), &count);
            assert!(matches!(d, engine::Decision::Skip));
            assert_eq!(count.load(Ordering::Relaxed), 0);
            assert_eq!(
                std::fs::metadata(mnt.path()).unwrap().modified().unwrap(),
                before.unwrap(),
                "a skipped foreign filesystem must not be written to"
            );
        }

        /// A zero `per_entry` (interrupted/degenerate calibration) never divides
        /// and never skips, but reading still stops at the threshold.
        #[test]
        fn zero_per_entry_descends_without_flagging() {
            let args = make_args(0, 7, false);
            let sd = no_shutdown();
            let count = AtomicU64::new(0);
            let info = engine::DirInfo {
                path: Path::new("/d"),
                dev: 0,
                ino: 0,
                size: u64::MAX,
                count: &stub_count,
            };
            let d = classify_dir(
                &info,
                &ctx(0, cal(0, 0), &Calibrator::new(&args, &sd)),
                &args,
                &AHashSet::new(),
                &count,
            );
            assert!(matches!(d, engine::Decision::Descend { limit: 7 }));
            assert_eq!(count.load(Ordering::Relaxed), 1);
        }

        /// Accurate mode reads a *blacklisted* (skipped) directory via
        /// `read_dir` — the one place it still counts exactly, since the walk
        /// never enumerates a skipped subtree. Exercises that path on a real dir
        /// without panicking; descended dirs get exact counts for free instead.
        #[test]
        fn accurate_mode_reads_blacklisted_dir() {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir(tmp.path().join("child")).unwrap();
            // blacklist=1, ratio=1: estimate 4096 > 1 → skip + accurate read.
            let mut args = (*make_args(0, 1, false)).clone();
            args.accurate = true;
            let sd = no_shutdown();
            let count = AtomicU64::new(0);
            let info = engine::DirInfo {
                path: tmp.path(),
                dev: 0,
                ino: 0,
                size: 4096,
                count: &real_count,
            };
            let d = classify_dir(
                &info,
                &ctx(0, cal(1, 0), &Calibrator::new(&args, &sd)),
                &args,
                &AHashSet::new(),
                &count,
            );
            assert!(matches!(d, engine::Decision::Skip));
            assert_eq!(count.load(Ordering::Relaxed), 1);
        }
    }

    mod parallel_search {
        use super::*;

        /// A `size_inode_ratio` of 0 must not cause a divide-by-zero panic; the
        /// zero-ratio guard returns `Decision::Descend` for every directory.
        #[test]
        fn zero_ratio_does_not_panic() {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir(tmp.path().join("sub")).unwrap();
            let meta = std::fs::metadata(tmp.path()).unwrap();
            let args = make_args(10_000, 100_000, false);

            // Must not panic; root should at minimum be counted.
            let count = parallel_search(
                tmp.path(),
                &meta,
                Calibration { per_entry: 0, overhead: 0, name_len: 0 },
                &Calibrator::new(&args, &no_shutdown()),
                &no_shutdown(),
                &args,
                &AHashSet::new(),
            );
            assert!(count >= 1);
        }

        /// Only directories explicitly listed in `skip_path` are excluded;
        /// every other directory, including the root, is still counted.
        #[test]
        fn skip_path_skips_only_listed_dirs() {
            let tmp = TempDir::new().unwrap();
            let keep = tmp.path().join("keep");
            let skip_me = tmp.path().join("skip_me");
            std::fs::create_dir(&keep).unwrap();
            std::fs::create_dir(&skip_me).unwrap();

            let meta = std::fs::metadata(tmp.path()).unwrap();
            // Thresholds set high enough that no directory is ever flagged.
            let args = make_args(u64::MAX, u64::MAX, false);

            let mut skip_set = AHashSet::new();
            skip_set.insert(skip_me);

            let count = parallel_search(
                tmp.path(),
                &meta,
                Calibration { per_entry: 1, overhead: 0, name_len: 0 },
                &Calibrator::new(&args, &no_shutdown()),
                &no_shutdown(),
                &args,
                &skip_set,
            );
            // root + keep = 2; skip_me is excluded and not counted.
            assert_eq!(count, 2);
        }

        /// With `one_filesystem = true`, directories on the same device as the
        /// scan root must not be skipped.
        #[test]
        fn one_filesystem_allows_same_device_dirs() {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir(tmp.path().join("sub")).unwrap();
            let meta = std::fs::metadata(tmp.path()).unwrap();
            let args = make_args(u64::MAX, u64::MAX, true);

            let count = parallel_search(
                tmp.path(),
                &meta,
                Calibration { per_entry: 1, overhead: 0, name_len: 0 },
                &Calibrator::new(&args, &no_shutdown()),
                &no_shutdown(),
                &args,
                &AHashSet::new(),
            );
            // Both root and sub share the same device and must be counted.
            assert!(count >= 2);
        }

        /// An alert-level directory (above `alert_threshold` but below
        /// `blacklist_threshold`) returns `Decision::Descend` so its children
        /// are still scanned.
        ///
        /// Relies on directories having a non-zero inode size, which is
        /// guaranteed on Linux but not on macOS/APFS.
        #[test]
        #[cfg(target_os = "linux")]
        fn alert_dir_subtree_is_still_scanned() {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir(tmp.path().join("child")).unwrap();
            let meta = std::fs::metadata(tmp.path()).unwrap();
            // alert=0: every directory with inode size > 0 triggers the
            // alert branch. blacklist=MAX: nothing is ever blacklisted.
            // ratio=1: approx_files = raw inode size in bytes.
            let args = make_args(0, u64::MAX, false);

            let count = parallel_search(
                tmp.path(),
                &meta,
                Calibration { per_entry: 1, overhead: 0, name_len: 0 },
                &Calibrator::new(&args, &no_shutdown()),
                &no_shutdown(),
                &args,
                &AHashSet::new(),
            );
            // root triggers alert but must Continue; child is then visited.
            assert_eq!(count, 2);
        }

        /// A blacklist-level directory returns `Decision::Skip` so its subtree
        /// is not scanned.
        ///
        /// Relies on directories having a non-zero inode size, which is
        /// guaranteed on Linux but not on macOS/APFS.
        #[test]
        #[cfg(target_os = "linux")]
        fn blacklist_dir_subtree_is_not_scanned() {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir(tmp.path().join("child")).unwrap();
            let meta = std::fs::metadata(tmp.path()).unwrap();
            // blacklist=1: any directory whose inode size > 1 byte is
            // blacklisted (Linux directories are typically 4096 bytes).
            // ratio=1: approx_files = raw inode size in bytes.
            let args = make_args(0, 1, false);

            let count = parallel_search(
                tmp.path(),
                &meta,
                Calibration { per_entry: 1, overhead: 0, name_len: 0 },
                &Calibrator::new(&args, &no_shutdown()),
                &no_shutdown(),
                &args,
                &AHashSet::new(),
            );
            // root is blacklisted → Skip → child is never visited;
            // root itself is counted before Skip is returned.
            assert_eq!(count, 1);
        }

        /// `approx_files` must be computed as `size / size_inode_ratio`. With a
        /// large ratio, correct division yields 0 (no threshold exceeded), so
        /// the child directory is still visited.
        ///
        /// Relies on directories having a non-zero inode size, which is
        /// guaranteed on Linux but not on macOS/APFS.
        #[test]
        #[cfg(target_os = "linux")]
        fn approx_files_uses_division_not_multiplication() {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir(tmp.path().join("child")).unwrap();
            let meta = std::fs::metadata(tmp.path()).unwrap();
            // ratio = 1_000_000: correct → 4096/1_000_000 = 0 (no flag);
            // bug    → 4096*1_000_000 = 4_096_000_000 >> blacklist (100_000)
            let args = make_args(0, 100_000, false);

            let count = parallel_search(
                tmp.path(),
                &meta,
                Calibration { per_entry: 1_000_000, overhead: 0, name_len: 0 },
                &Calibrator::new(&args, &no_shutdown()),
                &no_shutdown(),
                &args,
                &AHashSet::new(),
            );
            // Correct division: approx_files = 0 → no threshold fires →
            // child is visited → count = 2.
            assert_eq!(count, 2);
        }
    }
}
