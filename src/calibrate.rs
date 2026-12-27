// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
//
// SPDX-License-Identifier: MIT

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ahash::{AHashMap, AHashSet};
use anyhow::{Context, Error};
use fs_err as fs;
use indicatif::ProgressBar;
use tempfile::TempDir;

use crate::args;

/// Default `-c` batch size; the effective batch is at least [`MIN_BATCH`].
pub const DEFAULT_TEST_COUNT: u64 = 100;

/// Default calibration filename length (`-n`), a rough stand-in for real entry
/// names. Minimal names measure only the per-entry cost floor and bias the
/// walk's estimate high; this leans toward typical lengths (configurable).
pub const DEFAULT_NAME_LEN: usize = 24;

/// Minimum files created per calibration batch (a floor on `-c`).
const MIN_BATCH: u64 = 1000;
/// Hard ceiling on files created during calibration (degenerate-fs guard).
#[cfg(not(test))]
const FILE_CAP: u64 = 50_000;
/// Lower under test to keep the file-creation-heavy calibration tests fast; the
/// sampling and fit logic is identical at any cap.
#[cfg(test)]
const FILE_CAP: u64 = 5_000;

/// Per-entry cost and fixed overhead of a filesystem's directory inodes,
/// derived during calibration and consumed by the walk's entry-count estimate.
/// `per_entry == 0` is the sentinel for "flagging disabled" (degenerate
/// filesystem or interrupted calibration).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calibration {
    /// Marginal bytes per directory entry.
    pub per_entry: u64,
    /// Fixed directory overhead in bytes, subtracted before dividing.
    pub overhead: u64,
    /// Name length `per_entry` holds for, 0 if unknown (`-i`).
    pub name_len: u64,
}

impl Calibration {
    /// Flagging-disabled sentinel: degenerate or pseudo-filesystem, interrupted
    /// calibration, or a failed one on a filesystem [`builtin_ratio`] lacks.
    pub const DISABLED: Self = Self { per_entry: 0, overhead: 0, name_len: 0 };
}

impl Calibration {
    /// Refits `per_entry` to the names actually found in `dir`, the largest
    /// error in a size-based estimate.
    pub fn for_names(self, dir: &Path, mean_len: u64) -> Self {
        self.rescaled(fs_magic(dir), mean_len)
    }

    fn rescaled(self, magic: Option<u64>, mean_len: u64) -> Self {
        let sizes = magic.and_then(|m| {
            entry_size(m, self.name_len).zip(entry_size(m, mean_len))
        });
        match sizes {
            Some((base, actual)) if self.name_len > 0 && mean_len > 0 => {
                Self {
                    per_entry: (self.per_entry * actual + base / 2) / base,
                    name_len: mean_len,
                    ..self
                }
            }
            _ => self,
        }
    }
}

/// On-disk size of one directory entry, where it depends on the name length.
/// Only ratios of it are used, so block fill cancels out.
fn entry_size(magic: u64, name_len: u64) -> Option<u64> {
    match magic {
        EXT_MAGIC | OVERLAY_MAGIC => Some((8 + name_len).next_multiple_of(4)),
        XFS_MAGIC => Some((12 + name_len).next_multiple_of(8)),
        BTRFS_MAGIC => Some(2 * name_len),
        _ => None,
    }
}

const EXT_MAGIC: u64 = 0xEF53;
const XFS_MAGIC: u64 = 0x5846_5342;
const BTRFS_MAGIC: u64 = 0x9123_683E;
const ZFS_MAGIC: u64 = 0x2FC1_2FC1;
const TMPFS_MAGIC: u64 = 0x0102_1994;
const APFS_MAGIC: u64 = 0x1A;
const OVERLAY_MAGIC: u64 = 0x794C_7630;

/// Known bytes per entry, used instead of calibrating (see [`default_ratio`])
/// and where calibration can't run (read-only, no permission, out of inodes —
/// the last being a likely side effect of the very directories we hunt). Without
/// a ratio the walk opens black holes too, if only up to the blacklist
/// threshold. ext4, XFS, tmpfs and APFS were measured with names of
/// [`DEFAULT_NAME_LEN`]; btrfs (twice the name length) and ZFS (`st_size` *is*
/// the entry count) follow from their on-disk accounting. overlayfs passes on
/// the size its backing filesystem reports, so it gets a value between ext4 and
/// XFS. A directory merged from several layers shows only the topmost layer's
/// size and reads far too low; the read limit still bounds those.
fn builtin_ratio(magic: u64) -> Option<u64> {
    match magic {
        EXT_MAGIC => Some(47),
        XFS_MAGIC => Some(41),
        BTRFS_MAGIC => Some(48),
        APFS_MAGIC => Some(32),
        OVERLAY_MAGIC => Some(44),
        TMPFS_MAGIC => Some(20),
        ZFS_MAGIC => Some(1),
        _ => None,
    }
}

/// The [`builtin_ratio`] where it was verified against calibration across mkfs
/// and mount options: it agrees within a few percent, far less than the error
/// name length causes either way, so writing 50k files buys nothing. ZFS is
/// left out as untested.
fn default_ratio(magic: u64) -> Option<u64> {
    builtin_ratio(magic).filter(|_| magic != ZFS_MAGIC)
}

/// Kernel pseudo-filesystems: directory size says nothing about entries, and
/// creating files is refused or has side effects — a `mkdir` in cgroupfs makes a
/// cgroup that `TempDir` cannot remove again.
fn is_pseudo(magic: u64) -> bool {
    matches!(
        magic,
        0x9FA0 // proc
            | 0x6265_6572 // sysfs
            | 0x6367_7270 // cgroup2
            | 0x0027_E0EB // cgroup
            | 0x6265_6570 // configfs
            | 0x6462_6720 // debugfs
            | 0x7472_6163 // tracefs
            | 0x7363_6673 // securityfs
            | 0xF97C_FF8C // selinuxfs
            | 0xDE5E_81E4 // efivarfs
            | 0x6165_676C // pstore
            | 0xCAFE_4A11 // bpf
            | 0x1CD1 // devpts
            | 0x1980_0202 // mqueue
            | 0x9584_58F6 // hugetlbfs
            | 0x4249_4E4D // binfmt_misc
            | 0x6573_5543 // fusectl
    )
}

/// Filesystems whose directory size is a fixed formula over the entries, so
/// every mount or subvolume has the same geometry. btrfs gives each subvolume
/// its own device id; without this, crossing N of them costs N calibrations.
fn has_fixed_geometry(magic: u64) -> bool {
    matches!(magic, BTRFS_MAGIC | TMPFS_MAGIC)
}

#[derive(Default)]
struct Cache {
    by_dev: AHashMap<u64, Calibration>,
    /// Stand-ins for failed calibrations, by device. Kept apart because another
    /// scan root on the same device may well be writable.
    fallbacks: AHashMap<u64, Calibration>,
    /// Successful calibrations of [`has_fixed_geometry`] filesystems, by magic.
    by_type: AHashMap<u64, Calibration>,
    /// Filesystem types whose built-in ratio was already announced.
    announced: AHashSet<u64>,
}

/// Settles each filesystem's [`Calibration`] once per run, whether reached as a
/// scan root or by crossing a mount point.
pub struct Calibrator<'a> {
    args: &'a args::Args,
    shutdown: &'a AtomicBool,
    cache: Mutex<Cache>,
}

impl<'a> Calibrator<'a> {
    pub fn new(args: &'a args::Args, shutdown: &'a AtomicBool) -> Self {
        Self { args, shutdown, cache: Mutex::default() }
    }

    /// Forgets failed calibrations. Call before each scan root, so one
    /// unwritable root doesn't cost the later ones their calibration.
    pub fn retry_failed(&self) {
        self.cache.lock().unwrap().fallbacks.clear();
    }

    /// Calibration for device `dev`: the [`default_ratio`] unless calibration
    /// was asked for, disabled on pseudo-filesystems, else measured in a temp dir under `dir` on first encounter. `spinner` is paused meanwhile so calibration's messages
    /// render cleanly. A fixed `-i` ratio short-circuits without touching the
    /// filesystem. Precondition: gate behind the filesystem-boundary check so a
    /// filesystem that would be skipped is never written to.
    pub fn resolve(
        &self,
        dev: u64,
        dir: &Path,
        spinner: &ProgressBar,
    ) -> Calibration {
        if self.args.size_inode_ratio > 0 {
            return Calibration {
                per_entry: self.args.size_inode_ratio,
                overhead: 0,
                name_len: 0,
            };
        }
        // Held while calibrating: others wanting this device must wait anyway.
        let mut cache = self.cache.lock().unwrap();
        let cached = cache.by_dev.get(&dev).or(cache.fallbacks.get(&dev));
        if let Some(&cal) = cached {
            return cal;
        }

        let magic = fs_magic(dir);
        if magic.is_some_and(is_pseudo) {
            cache.by_dev.insert(dev, Calibration::DISABLED);
            return Calibration::DISABLED;
        }
        if !self.args.calibrate
            && let Some(m) = magic
            && let Some(per_entry) = default_ratio(m)
        {
            if cache.announced.insert(m) {
                spinner.suspend(|| {
                    crate::outln!(
                        "Using built-in ratio of {per_entry} bytes per entry \
                         for {}, --calibrate measures it instead",
                        fs_type_from_magic(m)
                    );
                });
            }
            let cal = builtin(per_entry);
            cache.by_dev.insert(dev, cal);
            return cal;
        }
        let shared = magic.filter(|&m| has_fixed_geometry(m));
        let known = shared.and_then(|m| cache.by_type.get(&m).copied());
        let measured =
            known.map_or_else(|| spinner.suspend(|| self.measure(dir)), Ok);
        match measured {
            Ok(cal) => {
                if let Some(m) = shared {
                    cache.by_type.insert(m, cal);
                }
                cache.by_dev.insert(dev, cal);
                cal
            }
            Err(e) => {
                let cal = spinner.suspend(|| fallback(dir, magic, &e));
                cache.fallbacks.insert(dev, cal);
                cal
            }
        }
    }

    fn measure(&self, dir: &Path) -> Result<Calibration, Error> {
        if is_read_only(dir) {
            anyhow::bail!("read-only filesystem");
        }
        let tmp = TempDir::new_in(dir)
            .context("cannot create calibration directory")?;
        get_inode_ratio(tmp.path(), dir, self.shutdown, self.args)
    }
}

fn builtin(per_entry: u64) -> Calibration {
    Calibration { per_entry, overhead: 0, name_len: DEFAULT_NAME_LEN as u64 }
}

/// Built-in calibration for a filesystem that could not be measured, telling
/// the user which of the two outcomes they got and why.
fn fallback(dir: &Path, magic: Option<u64>, why: &Error) -> Calibration {
    if let Some(per_entry) = magic.and_then(builtin_ratio) {
        crate::outln!(
            "Warning: cannot calibrate at {} ({why:#}); assuming {per_entry} \
             bytes per entry for {}, use -i to override",
            dir.display(),
            fs_type_name(dir)
        );
        return builtin(per_entry);
    }
    crate::outln!(
        "Warning: cannot calibrate at {} ({why:#}); size-based skipping \
         disabled there",
        dir.display()
    );
    Calibration::DISABLED
}

/// Least-squares-fits `size ≈ overhead + per_entry·n` over the large-N half of
/// the `(n_files, dir_size)` samples. The ratio is extrapolated onto
/// million-entry directories, so only the asymptotic slope matters; a global fit
/// would let the cheap first blocks (ext4 htree linear→hashed transition,
/// block-size rounding) skew it. A slope ≤ 0.5 byte/entry, or fewer than two
/// usable samples, yields `per_entry: 0` (flagging disabled).
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn fit_calibration(points: &[(u64, u64)]) -> Calibration {
    // Upper half by index — geometric sampling puts the largest N there. Fall
    // back to all points when that leaves fewer than two.
    let start = points.len() / 2;
    let window = match points.get(start..) {
        Some(w) if w.len() >= 2 => w,
        _ => points,
    };

    let n = window.len() as f64;
    if n < 2.0 {
        return Calibration::DISABLED;
    }

    let mean_x = window.iter().map(|&(x, _)| x as f64).sum::<f64>() / n;
    let mean_y = window.iter().map(|&(_, y)| y as f64).sum::<f64>() / n;

    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in window {
        let dx = x as f64 - mean_x;
        num += dx * (y as f64 - mean_y);
        den += dx * dx;
    }
    if den == 0.0 {
        return Calibration::DISABLED;
    }

    let slope = num / den;
    if slope <= 0.5 {
        return Calibration::DISABLED;
    }

    let intercept = mean_y - slope * mean_x;
    Calibration {
        per_entry: slope.round() as u64,
        overhead: intercept.round().max(0.0) as u64,
        name_len: 0,
    }
}

/// Whether `path` is on a read-only mount, where calibration — which must
/// create files — cannot run. Probes the mount flags rather than attempting a
/// write, so the skip reads as intent ("read-only") not a failed write. A
/// filesystem that can't be queried is assumed writable, letting calibration try
/// and surface any real error.
#[cfg(unix)]
pub fn is_read_only(path: &Path) -> bool {
    rustix::fs::statvfs(path).is_ok_and(|s| {
        s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY)
    })
}

#[cfg(not(unix))]
pub fn is_read_only(_path: &Path) -> bool {
    false
}

/// Human name for a statfs filesystem magic number; the raw hex for anything
/// not in the table. Kept pure (separate from the `statfs` call) so the mapping
/// is testable without a real mount.
fn fs_type_from_magic(magic: u64) -> String {
    let name = match magic {
        EXT_MAGIC => "ext2/3/4",
        XFS_MAGIC => "xfs",
        BTRFS_MAGIC => "btrfs",
        ZFS_MAGIC => "zfs",
        0xF2F5_2010 => "f2fs",
        0xCA45_1A4E => "bcachefs",
        TMPFS_MAGIC => "tmpfs",
        0x8584_58F6 => "ramfs",
        0x6969 => "nfs",
        0xFF53_4D42 => "cifs",
        0xFE53_4D42 => "smb2",
        OVERLAY_MAGIC => "overlayfs",
        0x6573_5546 => "fuse",
        0x7371_7368 => "squashfs",
        0x5265_4973 => "reiserfs",
        0x3153_464A => "jfs",
        0x0116_1970 => "gfs2",
        0x7461_636F => "ocfs2",
        0x00C3_6400 => "ceph",
        0x4D44 => "vfat",
        0x5346_544E => "ntfs",
        0x2011_BAB0 => "exfat",
        APFS_MAGIC => "apfs",
        0x9FA0 => "proc",
        0x6265_6572 => "sysfs",
        0x6367_7270 => "cgroup2",
        _ => return format!("unknown ({magic:#x})"),
    };
    name.to_owned()
}

/// statfs magic of the filesystem holding `path`; `None` if it can't be queried.
// `f_type` is signed on Linux (cast_sign_loss) and u32 on macOS
// (cast_lossless); the `as u64` cast is the common denominator.
#[cfg(unix)]
#[allow(clippy::cast_sign_loss, clippy::cast_lossless)]
fn fs_magic(path: &Path) -> Option<u64> {
    rustix::fs::statfs(path).ok().map(|st| st.f_type as u64)
}

#[cfg(not(unix))]
fn fs_magic(_path: &Path) -> Option<u64> {
    None
}

/// Filesystem type holding `path` (see [`fs_type_from_magic`]). `"unknown"` if
/// the filesystem cannot be queried.
pub fn fs_type_name(path: &Path) -> String {
    fs_magic(path).map_or_else(|| "unknown".to_owned(), fs_type_from_magic)
}

/// Derives the target filesystem's directory `Calibration` so the walk can
/// estimate entry counts from a single `stat` instead of an expensive `readdir`.
/// Creates files in `test_path` on the fixed geometric schedule up to
/// [`FILE_CAP`], then fits the samples. Files are created in order (not in
/// parallel) so the directory's on-disk layout — and hence the fitted ratio — is
/// reproducible across runs. `mount` is the filesystem location being calibrated
/// for (the scan root or a crossed mount point); it is used only in the start
/// message, while `test_path` is the temp dir the files actually go into.
///
/// Returns `per_entry: 0` (flagging disabled) if interrupted mid-calibration or
/// if the filesystem exposes no per-entry growth.
///
/// # Errors
/// Fails if a file cannot be created or the directory metadata cannot be read.
fn get_inode_ratio(
    test_path: &Path,
    mount: &Path,
    shutdown: &AtomicBool,
    args: &args::Args,
) -> Result<Calibration, Error> {
    crate::outln!(
        "Starting test directory calibration for mount {}, filesystem {}",
        mount.display(),
        fs_type_name(mount)
    );

    // `-c` floors the initial batch; doubling it each round (geometric sampling)
    // spreads samples across the large-N range the ratio is extrapolated onto.
    let mut batch = args.calibration_count.max(MIN_BATCH);

    // Padded names (see `DEFAULT_NAME_LEN`); the full index is always present,
    // so they stay unique past the pad.
    let name_len = args.calibration_name_length;

    // The empty-directory baseline anchors the regression's overhead term.
    let mut points: Vec<(u64, u64)> =
        vec![(
            0,
            crate::compat::dir_size(&fs::metadata(test_path).context(
                "Unable to retrieve calibration directory metadata",
            )?),
        )];
    let mut created: u64 = 0;

    let res: Result<(), Error> = (|| {
        loop {
            if shutdown.load(Ordering::Relaxed) {
                return Err(anyhow::anyhow!("shutdown requested"));
            }

            // Clamp the doubling batch so it never overshoots the cap.
            let this_batch = batch.min(FILE_CAP - created);
            let start = created;
            for i in start..start + this_batch {
                if shutdown.load(Ordering::Relaxed) {
                    return Err(anyhow::anyhow!("shutdown requested"));
                }
                fs::File::create(test_path.join(format!("{i:0name_len$}")))
                    .context("Unable to create test file")?;
            }
            created += this_batch;

            let size =
                crate::compat::dir_size(&fs::metadata(test_path).context(
                    "Unable to retrieve calibration directory metadata",
                )?);
            points.push((created, size));

            if created >= FILE_CAP {
                return Ok(());
            }

            batch = batch.saturating_mul(2);
        }
    })();

    // Propagate real errors; ignore the sentinel emitted on shutdown.
    if let Err(e) = res
        && !shutdown.load(Ordering::Relaxed)
    {
        return Err(e);
    }
    // Caller's TempDir cleans itself up on drop, so bailing out here is safe.
    if shutdown.load(Ordering::Relaxed) {
        return Ok(Calibration::DISABLED);
    }

    let mut cal = fit_calibration(&points);
    if cal.per_entry == 0 {
        crate::outln!(
            "Warning: filesystem does not expose per-entry directory growth; \
             size-based flagging disabled for this path."
        );
    } else {
        cal.name_len = name_len as u64;
        crate::outln!(
            "Calibration done. Bytes per entry: {}, fixed overhead: {} bytes",
            cal.per_entry,
            cal.overhead
        );
    }

    Ok(cal)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tempfile::TempDir;

    use super::{Calibration, FILE_CAP, fit_calibration, get_inode_ratio};
    use crate::args::Args;

    fn make_args(calibration_count: u64) -> Arc<Args> {
        Arc::new(Args {
            calibrate: true,
            calibration_count,
            calibration_name_length: super::DEFAULT_NAME_LEN,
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
        })
    }

    mod get_inode_ratio {
        use super::*;

        /// A calibration run cut short by a shutdown signal disables flagging
        /// (`per_entry == 0`) rather than erroring or guessing a ratio.
        #[test]
        fn returns_zero_on_shutdown() {
            let tmp = TempDir::new().unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            // Signal shutdown before the function even begins its loop.
            shutdown.store(true, Ordering::Relaxed);

            let result = get_inode_ratio(
                tmp.path(),
                tmp.path(),
                &shutdown,
                &make_args(100),
            );

            assert_eq!(result.unwrap(), Calibration::DISABLED);
        }

        /// Sanity: calibration completes without error when no shutdown
        /// signal is set.
        #[test]
        fn completes_without_error() {
            let tmp = TempDir::new().unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));

            let result = get_inode_ratio(
                tmp.path(),
                tmp.path(),
                &shutdown,
                &make_args(10),
            );

            assert!(
                result.is_ok(),
                "calibration should succeed when not interrupted"
            );
        }

        /// A small `calibration_count` is raised to the batch floor, so
        /// calibration still runs without panicking.
        #[test]
        fn small_calibration_count_uses_batch_floor() {
            let tmp = TempDir::new().unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));

            let result = get_inode_ratio(
                tmp.path(),
                tmp.path(),
                &shutdown,
                &make_args(1),
            );

            assert!(result.is_ok(), "calibration_count=1 must not panic");
        }

        /// Calibration samples the fixed schedule all the way to `FILE_CAP`
        /// every run — no variable early stop. Sampling the same span each time
        /// is what makes the fitted ratio reproducible across runs.
        #[test]
        fn samples_to_file_cap() {
            let tmp = TempDir::new().unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));

            get_inode_ratio(
                tmp.path(),
                tmp.path(),
                &shutdown,
                &make_args(100),
            )
            .unwrap();

            let created =
                std::fs::read_dir(tmp.path()).unwrap().count() as u64;
            assert_eq!(
                created, FILE_CAP,
                "calibration must sample the full schedule to the cap"
            );
        }

        /// The fitted ratio must recover a real directory's entry count. A
        /// fill-factor "correction" once made every estimate read 25% low.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[test]
        fn ratio_recovers_real_entry_count() {
            let tmp = TempDir::new().unwrap();
            // ext4 hashes names with a per-filesystem random seed: at the tests'
            // reduced FILE_CAP that alone moves the estimate by up to 20%.
            // overlayfs may sit on top of it.
            if matches!(
                super::super::fs_magic(tmp.path()),
                Some(super::super::EXT_MAGIC | super::super::OVERLAY_MAGIC)
            ) {
                return;
            }
            let stop = AtomicBool::new(false);
            let cal = get_inode_ratio(
                tmp.path(),
                tmp.path(),
                &stop,
                &make_args(100),
            )
            .unwrap();
            let size = std::fs::metadata(tmp.path()).unwrap().len();
            let est = (size - cal.overhead) / cal.per_entry;
            assert!(
                est.abs_diff(FILE_CAP) < FILE_CAP / 10,
                "estimated {est} of {FILE_CAP}"
            );
        }

        /// Calibration pads filenames to `calibration_name_length` so per-entry
        /// cost is measured against representative entries.
        #[test]
        fn pads_filenames_to_configured_length() {
            let tmp = TempDir::new().unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            let mut args = (*make_args(100)).clone();
            args.calibration_name_length = 24;

            get_inode_ratio(tmp.path(), tmp.path(), &shutdown, &args).unwrap();

            let mut saw_file = false;
            for entry in std::fs::read_dir(tmp.path()).unwrap() {
                let name = entry.unwrap().file_name();
                assert_eq!(
                    name.to_string_lossy().len(),
                    24,
                    "calibration filename {name:?} must be padded to 24 chars"
                );
                saw_file = true;
            }
            assert!(saw_file, "calibration must create at least one file");
        }
    }

    mod calibrator {
        use indicatif::ProgressBar;

        use super::super::Calibrator;
        use super::*;

        /// A filesystem is calibrated once: the second lookup must come from
        /// the cache, since its directory no longer exists.
        #[test]
        fn device_is_calibrated_once() {
            let (args, stop) = (make_args(100), AtomicBool::new(false));
            let cx = Calibrator::new(&args, &stop);
            let pb = ProgressBar::hidden();
            let tmp = TempDir::new().unwrap();
            let first = cx.resolve(99, tmp.path(), &pb);
            assert_ne!(first, Calibration::DISABLED);
            assert_eq!(
                first,
                cx.resolve(99, std::path::Path::new("/nonexistent"), &pb)
            );
        }

        /// ZFS and unknown types are measured even by default; the verified ones
        /// are not written to, whatever the state of the directory.
        #[test]
        fn verified_filesystems_need_no_calibration() {
            use super::super::{
                APFS_MAGIC, BTRFS_MAGIC, EXT_MAGIC, OVERLAY_MAGIC,
                TMPFS_MAGIC, XFS_MAGIC, ZFS_MAGIC, default_ratio,
            };

            for m in [
                EXT_MAGIC,
                XFS_MAGIC,
                BTRFS_MAGIC,
                TMPFS_MAGIC,
                APFS_MAGIC,
                OVERLAY_MAGIC,
            ] {
                assert!(default_ratio(m).is_some(), "{m:#x}");
            }
            assert_eq!(default_ratio(ZFS_MAGIC), None);
            assert_eq!(default_ratio(0x6969), None);
        }

        /// A failure is remembered while one root is scanned, but the next root
        /// on that device gets its own attempt.
        #[test]
        fn failed_calibration_is_retried_for_the_next_root() {
            let mut args = (*make_args(100)).clone();
            // Far from the default, so no built-in ratio can match by chance.
            args.calibration_name_length = 200;
            let stop = AtomicBool::new(false);
            let pb = ProgressBar::hidden();
            let good = TempDir::new().unwrap();
            let bad = good.path().join("file");
            std::fs::write(&bad, b"x").unwrap();
            let expected =
                Calibrator::new(&args, &stop).resolve(1, good.path(), &pb);

            let cx = Calibrator::new(&args, &stop);
            let failed = cx.resolve(1, &bad, &pb);
            assert_ne!(failed, expected);
            assert_eq!(cx.resolve(1, good.path(), &pb), failed);
            cx.retry_failed();
            assert_eq!(cx.resolve(1, good.path(), &pb), expected);
        }

        /// With a fixed `-i` ratio no calibration files are created.
        #[test]
        fn fixed_ratio_skips_calibration_files() {
            let mut args = (*make_args(100)).clone();
            args.size_inode_ratio = 21;
            let stop = AtomicBool::new(false);
            let tmp = TempDir::new().unwrap();
            // Unwritable by construction: a regular file, not a directory.
            let file = tmp.path().join("f");
            std::fs::write(&file, b"x").unwrap();
            assert_eq!(
                Calibrator::new(&args, &stop).resolve(
                    1,
                    &file,
                    &ProgressBar::hidden()
                ),
                Calibration { per_entry: 21, overhead: 0, name_len: 0 }
            );
        }
    }

    mod fallback {
        use super::super::{
            APFS_MAGIC, BTRFS_MAGIC, Calibration, EXT_MAGIC, TMPFS_MAGIC,
            XFS_MAGIC, ZFS_MAGIC, fallback, has_fixed_geometry,
        };

        fn ratio(magic: Option<u64>) -> Calibration {
            let why = anyhow::anyhow!("read-only filesystem");
            fallback(std::path::Path::new("/"), magic, &why)
        }

        /// A failed calibration must keep black-hole protection wherever the
        /// geometry is known.
        #[test]
        fn known_filesystems_keep_flagging() {
            for m in [
                EXT_MAGIC,
                XFS_MAGIC,
                BTRFS_MAGIC,
                ZFS_MAGIC,
                TMPFS_MAGIC,
                APFS_MAGIC,
            ] {
                assert_ne!(ratio(Some(m)), Calibration::DISABLED, "{m:#x}");
            }
        }

        /// No guessing where directory size is unspecified (NFS, unqueryable).
        #[test]
        fn unknown_filesystems_disable_flagging() {
            assert_eq!(ratio(Some(0x6969)), Calibration::DISABLED);
            assert_eq!(ratio(None), Calibration::DISABLED);
        }

        /// ext4/XFS geometry depends on mkfs options, so it is never shared
        /// between devices.
        #[test]
        fn only_formula_filesystems_share_calibration() {
            assert!(has_fixed_geometry(BTRFS_MAGIC));
            assert!(has_fixed_geometry(TMPFS_MAGIC));
            assert!(!has_fixed_geometry(EXT_MAGIC));
            assert!(!has_fixed_geometry(XFS_MAGIC));
        }
    }

    mod rescaled {
        use super::super::{
            APFS_MAGIC, BTRFS_MAGIC, EXT_MAGIC, XFS_MAGIC, builtin,
        };
        use super::*;

        /// Expected values are bytes per entry measured on real filesystems
        /// holding 60-150k random names of that length.
        #[test]
        fn matches_measured_geometry() {
            for (magic, base, len, measured) in [
                (EXT_MAGIC, 47, 12, 30u64),
                (EXT_MAGIC, 47, 37, 70),
                (EXT_MAGIC, 47, 128, 196),
                (XFS_MAGIC, 41, 12, 24),
                (XFS_MAGIC, 41, 37, 57),
                (XFS_MAGIC, 41, 128, 146),
                (BTRFS_MAGIC, 48, 37, 74),
                (APFS_MAGIC, 32, 60, 32),
            ] {
                let got = builtin(base).rescaled(Some(magic), len).per_entry;
                assert!(
                    got.abs_diff(measured) * 20 <= measured,
                    "{magic:#x} length {len}: {got} vs {measured}"
                );
            }
        }

        /// Without a reference length (`-i`), type or names nothing changes.
        #[test]
        fn unknown_inputs_leave_ratio_alone() {
            let fixed =
                Calibration { per_entry: 47, overhead: 0, name_len: 0 };
            assert_eq!(fixed.rescaled(Some(EXT_MAGIC), 37), fixed);
            assert_eq!(builtin(47).rescaled(None, 37), builtin(47));
            assert_eq!(builtin(47).rescaled(Some(EXT_MAGIC), 0), builtin(47));
        }
    }

    mod is_read_only {
        use tempfile::TempDir;

        use super::super::is_read_only;

        /// A normal writable temp dir is not read-only — guards against the
        /// probe misfiring and disabling calibration everywhere. (The read-only
        /// case needs a privileged mount and is exercised in manual validation.)
        #[test]
        fn writable_dir_is_not_read_only() {
            let tmp = TempDir::new().unwrap();
            assert!(!is_read_only(tmp.path()));
        }
    }

    mod fs_type_from_magic {
        use super::super::fs_type_from_magic;

        /// A known magic maps to its filesystem name.
        #[test]
        fn known_magic_maps_to_name() {
            assert_eq!(fs_type_from_magic(0xEF53), "ext2/3/4");
            assert_eq!(fs_type_from_magic(0x0102_1994), "tmpfs");
            assert_eq!(fs_type_from_magic(0x1A), "apfs");
        }

        /// An unrecognized magic falls back to its raw hex value.
        #[test]
        fn unknown_magic_falls_back_to_hex() {
            assert_eq!(fs_type_from_magic(0xDEAD), "unknown (0xdead)");
        }
    }

    mod fit_calibration {
        use super::*;

        /// A perfectly linear sample set recovers the exact slope (`per_entry`)
        /// and intercept (`overhead`).
        #[test]
        fn clean_line_recovers_slope_and_intercept() {
            let pts: Vec<(u64, u64)> = (0..=4u64)
                .map(|k| (k * 1000, 4096 + 12 * (k * 1000)))
                .collect();
            let cal = fit_calibration(&pts);
            assert_eq!(
                cal,
                Calibration { per_entry: 12, overhead: 4096, name_len: 0 }
            );
        }

        /// A directory whose size never changes is degenerate → `per_entry` 0.
        #[test]
        fn flat_points_are_degenerate() {
            let pts = [(0u64, 4096u64), (1000, 4096), (2000, 4096)];
            assert_eq!(fit_calibration(&pts), Calibration::DISABLED);
        }

        /// Two points are the minimum viable fit.
        #[test]
        fn two_points_minimum_fit() {
            let pts = [(0u64, 100u64), (10, 200)];
            assert_eq!(
                fit_calibration(&pts),
                Calibration { per_entry: 10, overhead: 100, name_len: 0 }
            );
        }

        /// A slope at or below 0.5 byte/entry is treated as degenerate.
        #[test]
        fn sub_half_slope_is_degenerate() {
            let pts = [(0u64, 0u64), (10, 4)]; // slope 0.4
            assert_eq!(fit_calibration(&pts).per_entry, 0);
        }

        /// A line extrapolating to a negative intercept clamps overhead to 0.
        #[test]
        fn negative_intercept_clamped_to_zero() {
            let pts = [(10u64, 50u64), (20, 150), (30, 250)]; // y = 10x - 50
            assert_eq!(
                fit_calibration(&pts),
                Calibration { per_entry: 10, overhead: 0, name_len: 0 }
            );
        }

        /// The fit tracks the large-N (asymptotic) regime, not a global average
        /// the cheap small-N samples would skew — that regime governs the
        /// million-entry directories the ratio is extrapolated onto.
        #[test]
        fn large_n_regime_sets_slope_and_overhead() {
            let pts = [
                (0u64, 1_000u64),
                (1_000, 3_000),
                (2_000, 5_000),
                (3_000, 7_000), // small-N slope 2
                (4_000, 85_000),
                (5_000, 105_000),
                (6_000, 125_000),
                (7_000, 145_000), // large-N slope 20, intercept 5000
            ];
            assert_eq!(
                fit_calibration(&pts),
                Calibration { per_entry: 20, overhead: 5_000, name_len: 0 }
            );
        }

        /// Degeneracy is judged on the large-N regime: small-N growth that
        /// plateaus later exposes no usable per-entry signal where it matters.
        #[test]
        fn flat_large_n_is_degenerate() {
            let pts = [
                (0u64, 1000u64),
                (1000, 5000),
                (2000, 9000), // grows early
                (3000, 9000),
                (4000, 9000),
                (5000, 9000), // plateaus at large N
            ];
            assert_eq!(fit_calibration(&pts).per_entry, 0);
        }

        /// Fewer than two points cannot define a line → degenerate.
        #[test]
        fn fewer_than_two_points_are_degenerate() {
            assert_eq!(fit_calibration(&[(0, 4096)]), Calibration::DISABLED);
            assert_eq!(fit_calibration(&[]), Calibration::DISABLED);
        }
    }
}
