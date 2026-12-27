# findlargedir

[![GitHub license](https://img.shields.io/github/license/dkorunic/findlargedir.svg)](https://github.com/dkorunic/findlargedir/blob/master/LICENSE.txt)
[![GitHub release](https://img.shields.io/github/release/dkorunic/findlargedir.svg)](https://github.com/dkorunic/findlargedir/releases/latest)
[![release](https://github.com/dkorunic/findlargedir/actions/workflows/release.yml/badge.svg)](https://github.com/dkorunic/findlargedir/actions/workflows/release.yml)

![](ferris.png)

(Ferris the Detective by [Esther Arzola](https://www.redbubble.com/people/earzola/shop), original design by [Karen Rustad Tölva](https://www.rustacean.net))

## About

`findlargedir` is a tool written specifically to help **quickly** identify "black hole" directories on any filesystem — directories with an extremely large number of entries in a flat structure (100k+). When a directory contains **many entries** (files or subdirectories), listing its contents becomes progressively slower, degrading the performance of every process that needs to read it. Processes reading large directory inodes can freeze in **uninterruptible sleep** ("D" state) for extended periods. Depending on the filesystem, this may start becoming noticeable around 100k entries and can be a severe performance problem at 1M+ entries.

Such directories mostly **cannot shrink back** even after their contents are cleaned up, because most Linux and Unix filesystems do not support directory inode shrinking (ext3/ext4 being a prime example). This situation commonly arises with forgotten web session directories (e.g. PHP session folders with GC intervals set to several days), CMS cache and compiled template directories, or POSIX filesystem emulations over object storage.

The program identifies these directories from the size of their inode, using the filesystem's **bytes-per-entry ratio**. For ext2/3/4, XFS, btrfs, tmpfs, overlayfs and APFS that ratio is **built in**, so a scan writes nothing. On any other filesystem except kernel pseudo-filesystems (`/proc`, `/sys`, …), which are never written to, or with `--calibrate`, it is measured by **calibration**: files are created (in order, up to a fixed budget) in a temporary directory on the target filesystem, and a line is fitted to how the directory's inode size grows.

It then uses that ratio to **estimate** each directory's entry count from a single `O(1)` `stat`, so it can decide whether to descend a directory or **skip** an entire subtree — without ever performing the expensive full directory read that would freeze the process on a black hole. Only a directory estimated at more than **10 times** the blacklist threshold is skipped this way. Every other directory is read, but **no further than the threshold**: below it you get the **exact** entry count, harvested for free from the traversal, and past it "at least" the threshold plus a size-based figure, corrected for the length of the names just read. The estimate alone is never trusted with a borderline directory (it is only approximate: past deletions and names longer than about 24 characters inflate it, shorter names deflate it). While many tools exist to scan filesystems (`find`, `du`, `ncdu`, etc.), none of them use heuristics to skip expensive lookups because they are designed for **full accuracy**. This tool is instead designed to use heuristics and alert on problems **without getting stuck** on the very directories it is trying to find.

By default, the program **does not follow symlinks** (use `-f` to enable). Calibration, where it runs, needs **read/write permissions**; if it fails (read-only, no permission, out of inodes) the built-in ratio is used, for ZFS too, and on types without one nothing is skipped by size and only the read limit applies. When crossing mount points (`-m`/`--cross-filesystem`), **each filesystem gets its own ratio**, since per-entry geometry differs across filesystem types. A filesystem is calibrated at most once per run, however many `<PATH>`s share it.

![Demo](demo.gif)

## Caveats

- Calibration, on filesystems without a built-in ratio or with `--calibrate`, creates a temporary directory of up to 50,000 empty files and removes it afterwards. `-i` avoids it everywhere.
- The built-in ratio reads about 30% low on ext4 formatted without `dir_index`; use `--calibrate` there.
- On overlayfs, a directory merged from several layers reports only the topmost layer's size, so its size-based figure can be far too low. Reading still stops at the blacklist threshold.
- Accurate mode (`-a`) reads directories past the blacklist threshold in full to get an exact count, which can stall the process on a true black hole. Directories below the threshold are counted exactly without it.
- Without `-a`, subdirectories listed after the point where reading stopped are not scanned.

## Usage

```shell
find all blackhole directories with a huge amount of filesystem entries in a flat structure

Usage: findlargedir [OPTIONS] <PATH>...

Arguments:
  <PATH>...  Paths to check for large directories

Options:
  -f, --follow-symlinks              Follow symlinks
  -a, --accurate                     Perform accurate directory entry counting
  -o, --one-filesystem               Do not cross mount points (default)
  -m, --cross-filesystem             Cross mount points
      --calibrate                    Measure bytes per entry by creating files, even where a built-in ratio exists (implied by -c, -n, -t)
  -c, --calibration-count <N>        Calibration batch size (raised to a 1000-file minimum) [default: 100]
  -n, --calibration-name-length <N>  Calibration filename length (1..=255) [default: 24]
  -A, --alert-threshold <N>          Alert threshold count (print the directory) [default: 10000]
  -B, --blacklist-threshold <N>      Blacklist threshold count (stop reading the directory past it) [default: 100000]
  -x, --threads <N>                  Total thread budget; one is reserved for coordination, N-1 workers scan (2..=65535) [default: CPUs]
  -p, --updates <SECONDS>            Seconds between status updates, set to 0 to disable [default: 20]
  -i, --size-inode-ratio <N>         Use this bytes-per-entry ratio instead of a built-in or calibrated one [default: 0]
  -t, --calibration-path <PATH>      Custom calibration directory path (must be on the same filesystem as PATH)
  -s, --skip-path <PATH>             Directories to exclude from scanning (repeatable)
  -h, --help                         Print help
  -V, --version                      Print version
```

**Accurate mode** (`-a`) only affects directories *over the blacklist threshold*: instead of stopping there, or skipping them on the size estimate, it reads them in full (`readdir`) to get an exact count. Be aware this is exactly the operation that can stall the process for extended periods on a true black hole. Smaller directories are already reported with exact counts, so `-a` is rarely needed.

**One-filesystem mode** (`-o`) prevents the scan from descending into mounted filesystems, similar to `find -xdev`. It is enabled by default, so `-o` is only ever explicit. Passing `-m`/`--cross-filesystem` instead scans across mount points; each distinct filesystem encountered then gets its own ratio, cached for the rest of the run. When calibrating, btrfs subvolumes and tmpfs mounts share one calibration per type.

**Aliases**: a large directory reached by several paths (bind mounts, or symlinks under `-f`) is reported once, with a note counting the other paths.

**Deep trees** past `PATH_MAX` are still traversed on Unix: the walker descends component-by-component from the scan root's file descriptor when a full path becomes unusable. Directories that cannot be stat'ed or opened (permissions, races) are counted and summarised at the end of each scan; dangling symlinks under `-f` are not.

**Calibrating** (`--calibrate`) measures the ratio instead of using the built-in one, for filesystems formatted with unusual options. The options that tune calibration (`-c`, `-n`, `-t`) imply it. Supplying a ratio with `-i` writes no files on any filesystem and overrides calibration; combining the two produces a warning.

**Calibration filename length** (`-n`) sets the length of the names used for the temporary calibration files. The default (24) approximates typical real-world entry names so the measured per-entry cost is representative; match it to the names you expect in large directories, since name length affects the estimate more than anything else (except on tmpfs and APFS).

Setting `-p 0` disables periodic status updates.

**Path handling**: every `<PATH>` and the `-t` directory are checked before the first scan starts. A `<PATH>` nested inside an earlier one is skipped rather than scanned twice, unless it sits on a separate mount that the earlier scan did not cross. `<PATH>` and `-s` values are normalised (symlinks resolved); matching is literal, so under `-f` a directory reached through a symlink is excluded by the path it was reached through, not the link's target. SIGINT/SIGTERM/SIGHUP and a closed stdout (`| head`) stop gracefully at the next opportunity, removing calibration files and exiting with 128+signo (a further SIGINT or SIGTERM exits immediately); SIGQUIT keeps its default core-dump action.

## Benchmarks

A [Criterion](https://github.com/bheisler/criterion.rs) harness lives in
[`benches/walk.rs`](benches/walk.rs). It runs both `findlargedir` and GNU
`find` **as subprocesses** so the comparison is fair — each pays full process
startup plus a complete traversal — and times them over a shallow clone of the
Linux kernel source tree, in two scenarios: warm cache (data in RAM) and cold
cache (caches dropped before every run).

```shell
# Clones torvalds/linux into benches/linux_root on first run; reuse a
# checkout with BENCH_WALK_DIR=/path. Shorten a run with --measurement-time.
cargo bench --bench walk
```

The two commands measured are the functional equivalents of one another:

```shell
findlargedir <root>                                # walk (calibrate first where needed)
find <root> -xdev -type d -size +200000c           # flag large dir inodes
```

### Results

These figures predate built-in ratios, when every default run calibrated first;
that is now what `--calibrate` does, and the default on ext4 behaves like the
`-i` row.

Measured on an 8-core Xeon E5-1630 v3 @ 3.70 GHz, ext4 on local SSD, against
the kernel tree (≈6,160 directories, 2.0 GB), `find` = GNU findutils 4.9.0.

**Warm cache** — Criterion warms up before sampling, so these numbers isolate
CPU and syscall cost with disk latency removed:

```text
walk_linux_kernel/findlargedir   time:   [106.78 ms  107.56 ms  108.37 ms]
walk_linux_kernel/find           time:   [ 80.60 ms   81.03 ms   81.49 ms]
```

| Command (warm) | Median | Notes |
|---|---|---|
| GNU `find` | **81.0 ms** | read-only `readdir` + `stat`, size filter |
| `findlargedir --calibrate` | **107.6 ms** | calibration + parallel walk |
| `findlargedir` (default) or `-i <ratio>` | **~20–40 ms** | walk only |

**Cold cache** — the `walk_linux_kernel_cold` group drops the page, dentry and
inode caches (`sync; echo 3 > /proc/sys/vm/drop_caches`) before *every*
traversal, so each run pays real disk I/O. Needs root; skipped with a warning
otherwise:

```text
walk_linux_kernel_cold/findlargedir   time:   [1.7572 s  1.8655 s  2.0078 s]
walk_linux_kernel_cold/find           time:   [2.3978 s  2.4156 s  2.4342 s]
```

| Command (cold) | Median | vs `find` |
|---|---|---|
| `findlargedir --calibrate` | **1.87 s** | **1.30× faster** |
| GNU `find` | **2.42 s** | — |

### What the numbers mean

The two scenarios tell opposite stories, and both are expected.

**Warm cache — `find` beats a calibrating run (~1.3×).** With every inode already in RAM there is
no disk latency to hide, so the comparison reduces to raw work done, and a
calibrating `findlargedir` run does *more*: it first creates and deletes files to
calibrate the filesystem's bytes-per-entry ratio. That one-time write is the
bulk of its time — skipping it (the default with a built-in ratio, or `-i`)
drops the whole run to ~20–40 ms, *faster* than `find`. So the traversal itself
was never the bottleneck here; calibration was.

**Cold cache — `findlargedir` wins (~1.3×).** Once the data must come off disk,
`findlargedir`'s parallel walk (one worker per CPU by default) overlaps the
per-directory `stat` seeks that single-threaded `find` issues one after
another, and that overlap more than repays the calibration cost. Disk latency — not CPU — now dominates,
which is the state real filesystems are usually in.

And this corpus *understates* the real-world gap, because the kernel tree has
only a few thousand directories and **no "black hole" directories at all**.
`findlargedir`'s core trick is to estimate a directory's entry count from its
inode size — one `O(1)` `stat` — instead of enumerating it. On a tree that
actually holds directories with hundreds of thousands to millions of entries,
`find` must `readdir` every one of those entries while `findlargedir` reads a
single inode size and moves on. There the modest 1.3× widens into the
order-of-magnitude range, and grows further on slow or high-latency storage
(spinning disks, RAID, network/object filesystems) — the workloads the tool is
built for.
