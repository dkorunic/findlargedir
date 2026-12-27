findlargedir(1)

# NAME

findlargedir - find blackhole directories with huge numbers of entries

# SYNOPSIS

*findlargedir* [_OPTIONS_] _PATH_...

# DESCRIPTION

*findlargedir* scans each _PATH_ for "blackhole" directories — directories
holding an extremely large number of entries in a single flat level, which
degrade filesystem performance and, on most Unix filesystems (ext3/ext4 among
them), *cannot shrink back* once grown. They typically arise from forgotten web
session stores, CMS cache or compiled-template directories, or POSIX emulations
over object storage.

To avoid the very cost it is hunting for — a full *readdir*(3) over a
multi-million-entry directory can wedge a process in uninterruptible sleep —
*findlargedir* works in two phases:

. *Ratio.* It settles how many bytes a directory grows per entry: a built-in
  value on ext2/3/4, XFS, btrfs, tmpfs, overlayfs and APFS, otherwise (or with
  *--calibrate*) one measured by creating and removing empty files. Kernel
  pseudo-filesystems such as /proc and /sys are never written to.
. *Parallel walk.* It walks the tree with its own work-stealing engine,
  visiting directories only. A directory whose *estimated* entry count (from
  its inode size and that ratio) exceeds ten times the blacklist
  threshold is reported and its subtree is *skipped unread*. Every other
  directory is read, but no further than the blacklist threshold: below it the
  *exact* entry count is known, past it the directory is reported as holding
  "at least" that many.

Each _PATH_ must be an existing directory. A _PATH_ nested inside an earlier
_PATH_ is skipped rather than scanned twice, unless it is on a separate mount
that the earlier scan did not cross. By default symbolic links are
not followed and mount points are not crossed. The thread budget defaults to
the logical CPU count, with one thread reserved for coordination (see *-x*).

A large directory reached by several paths (bind mounts, or symbolic links with
*-f*) is reported once, with a note counting the other paths.

Directories nested deeper than PATH_MAX are still traversed on Unix, by
descending component-by-component from the scan root's file descriptor.
Directories that cannot be stat'ed or opened (permissions, races) are counted
and summarised at the end of each scan; dangling symbolic links are not.

Calibration writes to the target filesystem, so it needs a user who can create
files there (often *root*). Where it is impossible (read-only, no permission,
out of inodes) the built-in ratio is used, for ZFS too; other filesystem types are
never skipped by size, and only the read limit applies. *-i* skips
calibration entirely. Each filesystem is calibrated at most once per run.

# OPTIONS

## Traversal

*-f*, *--follow-symlinks*
	Follow symbolic links. Off by default.

*-o*, *--one-filesystem*
	Do not descend into directories on other filesystems (the default).

*-m*, *--cross-filesystem*
	Cross mount points. Each filesystem encountered gets its own ratio,
	since per-entry inode geometry differs between filesystems.

*-x*, *--threads* _N_
	Total thread budget (2..=65535). One thread is reserved for
	coordination (calibration, output, progress), so _N_ threads spawn
	_N_-1 walk workers. Default: the logical CPU count.

*-s*, *--skip-path* _PATH_
	Exclude _PATH_ from scanning (repeatable). A skip path that is absent on
	this host is accepted, so virtual or optional paths can be listed
	unconditionally. Matching is literal after normalisation: with *-f*, a
	directory reached through a symbolic link is matched by the path it was
	reached through, not by the link's target.

## Detection thresholds

*-A*, *--alert-threshold* _N_
	Report a directory holding more than _N_ entries as a yellow alert, judged
	on the entries actually counted. Default: _10000_.
	Must be strictly less than the blacklist threshold.

*-B*, *--blacklist-threshold* _N_
	Report a directory holding more than _N_ entries as a red offender and
	*stop reading it* there; subdirectories listed later are not scanned. A
	directory estimated at more than ten times _N_ is not opened at all. The
	estimate comes from the directory's size, which past deletions and long
	entry names inflate and short names deflate. For a directory that was read,
	it is corrected for the length of the names seen.
	Default: _100000_.

*-a*, *--accurate*
	Count directories over the blacklist threshold in full instead of stopping
	there or reporting the estimate, accepting the extra cost. Smaller
	directories are always reported on their exact count regardless.

## Calibration

*--calibrate*
	Measure bytes per entry even where a built-in ratio exists, for example on
	ext4 formatted without dir_index, where the built-in one reads about 30%
	low. Creates up to 50,000 empty files in a temporary directory. Implied by
	*-c*, *-n* and *-t*.

*-c*, *--calibration-count* _N_
	Calibration batch size, raised to a 1000-file minimum. Default: _100_.

*-n*, *--calibration-name-length* _N_
	Length of the zero-padded names used for calibration files (1..=255),
	matched to typical real entry names so the per-entry cost is
	representative. Default: _24_.

*-t*, *--calibration-path* _PATH_
	Calibrate in _PATH_ instead of the scan root (for example a writable
	directory on the same filesystem). _PATH_ must reside on the same
	filesystem as the scan root; *findlargedir* refuses to run otherwise,
	since a ratio fitted on the wrong filesystem would misdrive the
	subtree-skip heuristic.

*-i*, *--size-inode-ratio* _N_
	Use _N_ bytes per entry instead of a built-in or calibrated ratio (fixed
	overhead is taken as zero). Overrides the calibration options; combining
	them produces a warning. Default: _0_ (not set).

## Output

*-p*, *--updates* _SECONDS_
	Seconds between progress status updates; _0_ disables them. Default: _20_.

## Information

*-h*, *--help*
	Print a short usage summary and exit.

*-V*, *--version*
	Print version information and exit.

# EXAMPLES

Scan a single tree:

```
findlargedir /var/www
```

Scan as *root* so every directory can be read:

```
sudo findlargedir /
```

Measure the ratio for long file names, such as session files, instead of using
the built-in one:

```
findlargedir -n 37 /var/lib/php/sessions
```

Supply a known bytes-per-entry ratio, so no filesystem is ever written to:

```
findlargedir -i 47 /var/www
```

Cross mount points:

```
findlargedir -m /
```

Exclude virtual and irrelevant trees from the scan:

```
findlargedir -s /proc -s /sys -s /var/lib/docker /
```

Lower the alert threshold to surface smaller offenders, and report exact counts
even for blacklisted directories:

```
findlargedir -A 1000 -B 50000 -a /srv
```

Calibrate in a writable scratch directory on the same filesystem when the scan
root itself is awkward to write into:

```
findlargedir -t /srv/scratch /srv/objectstore
```

Run quietly, without periodic progress updates:

```
findlargedir -p 0 /data
```

# SIGNALS

*SIGINT*, *SIGTERM*, *SIGHUP*
	Set the shutdown flag: calibration and the walk stop at the next
	opportunity (the next calibration file or directory entry) and the
	program removes its calibration files and exits with status 128+signo. A
	further SIGINT or SIGTERM exits immediately. SIGHUP stays ignored if it
	was ignored on entry, as under *nohup*(1).

*SIGPIPE*
	Ignored; a closed standard output stops the scan the same way instead.

*SIGQUIT*
	Not handled; the default action applies (terminate with a core dump).
	Use it when the process is wedged and a core dump is wanted.

# EXIT STATUS

*0*
	Success.

*1*
	A runtime error occurred — for example standard output could not be written, the alert threshold was not strictly
	less than the blacklist threshold, the *-t* directory is on a different
	filesystem than the scan root, or the interrupt handler could not be
	installed.

*2*
	Invalid command-line usage — an unrecognized option, a bad numeric value, a
	calibration name length outside 1..=255, a thread count outside 2..=65535,
	a _PATH_ that is not an existing directory, or no _PATH_ at all.

*129*, *130*, *141*, *143*
	The scan is incomplete: it was stopped by SIGHUP, SIGINT, a closed standard
	output or SIGTERM respectively.

# BUGS

A scan root whose own path exceeds PATH_MAX cannot be traversed (the anchor
for component-wise descent cannot be opened); scan from a shorter path
instead. On platforms without O_PATH (macOS), that descent also requires read
permission on every transit directory; Linux needs none.

If *findlargedir* is killed with SIGKILL during calibration, its temporary
directory (a name beginning with .tmp, holding up to 50,000 empty files) may
be left behind in the calibration directory.

Bugs and patches: <https://github.com/dkorunic/findlargedir>.

# SEE ALSO

*find*(1), *du*(1), *stat*(2), *readdir*(3)

# AUTHORS

Maintained by Dinko Korunic <dinko.korunic@gmail.com>. Source, bug reports and
the complete option list: <https://github.com/dkorunic/findlargedir>.
