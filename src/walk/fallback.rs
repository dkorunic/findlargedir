// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
//
// SPDX-License-Identifier: MIT

//! Non-Unix leaf I/O for the walker, built on std::fs.

use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::{ChildKind, Listing};

pub(crate) struct DirHandle(std::fs::ReadDir);

/// Mirrors the unix leaf's anchor context. Unused here: std has no stable
/// dirfd API, so >PATH_MAX traversal is unsupported on this platform and such
/// directories keep failing into the engine's error counters.
#[allow(dead_code)]
pub(crate) struct RootCtx<'a> {
    pub fd: Option<&'a ()>,
    pub path: &'a Path,
}

/// Mirrors the unix leaf; nothing to anchor on this platform.
pub(crate) fn open_root(_root: &Path) -> io::Result<()> {
    Ok(())
}

fn path_hash(path: &Path) -> u64 {
    let canon =
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut h = std::collections::hash_map::DefaultHasher::new();
    canon.hash(&mut h);
    h.finish()
}

/// `(dev=0, ino=path-hash, size, is_dir)`. `size` is `Metadata::len()`, which
/// for a directory bears no relation to inode allocation size, so findlargedir's
/// byte-size heuristic is effectively inert on non-unix (a documented limitation).
pub(crate) fn stat_dir(
    path: &Path,
    follow: bool,
    _root: &RootCtx,
) -> io::Result<(u64, u64, u64, bool)> {
    let md = if follow {
        std::fs::metadata(path)?
    } else {
        std::fs::symlink_metadata(path)?
    };
    Ok((0, path_hash(path), md.len(), md.is_dir()))
}

pub(crate) fn open_dir(
    path: &Path,
    _follow: bool,
    _root: &RootCtx,
) -> io::Result<DirHandle> {
    Ok(DirHandle(std::fs::read_dir(path)?))
}

/// Returns the entry count alongside the enumeration result, invoking `f` per
/// traversable entry and polling `shutdown` per entry for an early stop;
/// `ReadDir` already omits `.`/`..`. See the unix leaf for the full contract.
pub(crate) fn for_each_entry(
    d: DirHandle,
    parent: &Path,
    limit: u64,
    shutdown: &AtomicBool,
    mut f: impl FnMut(PathBuf, Option<ChildKind>),
) -> Listing {
    // `name_bytes` stays 0: no entry-size model exists for this platform.
    let mut seen = Listing { entries: 0, name_bytes: 0, end: Ok(true) };
    for entry in d.0 {
        if shutdown.load(Ordering::Relaxed) {
            seen.end = Err(io::ErrorKind::Interrupted.into());
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                seen.end = Err(e);
                break;
            }
        };
        seen.entries += 1;
        if seen.entries > limit {
            seen.end = Ok(false);
            break;
        }
        let kind = entry.file_type().ok().map(map_type);
        // Mirror the unix leaf: don't allocate child paths for entries the
        // walker never traverses.
        if matches!(kind, Some(ChildKind::Other)) {
            continue;
        }
        f(parent.join(entry.file_name()), kind);
    }
    seen
}

pub(crate) fn lstat_kind(
    path: &Path,
    _root: &RootCtx,
) -> io::Result<ChildKind> {
    Ok(map_type(std::fs::symlink_metadata(path)?.file_type()))
}

/// Exact live entry count of `path` (no descent). Mirrors the unix leaf; a
/// mid-read error or a shutdown is propagated for the caller to fall back to the estimate.
pub(crate) fn count_entries(
    path: &Path,
    follow: bool,
    root: &RootCtx,
    shutdown: &AtomicBool,
) -> io::Result<u64> {
    let dir = open_dir(path, follow, root)?;
    let seen = for_each_entry(dir, path, u64::MAX, shutdown, |_, _| {});
    seen.end.map(|_| seen.entries)
}

fn map_type(ft: std::fs::FileType) -> ChildKind {
    if ft.is_dir() {
        ChildKind::Dir
    } else if ft.is_symlink() {
        ChildKind::Symlink
    } else {
        ChildKind::Other
    }
}
