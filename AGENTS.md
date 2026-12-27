# AGENTS.md

`findlargedir` scans filesystems for "black hole" directories — directories with extreme numbers of flat entries that degrade `readdir` performance. Single binary, no subcommand.

## Commands

```sh
cargo fmt           # rustfmt.toml: max_width=79 + use_small_heuristics="max"
cargo clippy -- -D warnings
cargo test
cargo build --release
cargo bench --bench walk   # findlargedir vs GNU find; clones Linux kernel into benches/linux_root (BENCH_WALK_DIR to reuse). Warm + cold groups; cold drops caches via /proc/sys/vm/drop_caches (needs root, else skipped)
scdoc < man/findlargedir.1.scd > man/findlargedir.1   # regenerate the man page
```

Man page: authored in `man/findlargedir.1.scd` (scdoc), generated roff committed and bundled into release archives via `dist-workspace.toml` `include`. `OPTIONS`/`EXAMPLES` are hand-maintained — keep in sync with `args.rs` `print_help` and the README.

## Pinning

Edition 2024, MSRV 1.88–1.93. No `rust-toolchain.toml` — pin toolchain manually if building elsewhere.

## Architecture

| File | Responsibility |
|---|---|
| `src/main.rs` | CLI entry; loops over paths, calibration, walk |
| `src/args.rs` | `lexopt` hand-rolled args (`Args::from_parser` loop); path/thread validation; hand-maintained `--help`/`--version` |
| `src/compat.rs` | `cfg`-shims for the two `MetadataExt` uses (`dev`, `dir_size`) stable std lacks off-unix |
| `src/calibrate.rs` | Calibration: ordered geometric batch file-create to `FILE_CAP` + large-N `fit_calibration` → `Calibration{per_entry,overhead}`; `Calibrator` (run-wide per-device cache, built-in fallback ratios) |
| `src/walk.rs` | `parallel_search` policy: `ScanContext` (root vs foreign calibration, offender dedupe) + `classify_dir` (estimate skip) + `report_dir`/`offender_tier` (exact reporting) + `print_offender` |
| `src/walk/engine.rs` | `crossbeam-deque` work-stealing scheduler; `walk_dirs` (`classify`+`report`) + `Decision` (with read `limit`)/`DirInfo`; unconditional `(dev,ino)` ancestor-chain loop guard; `WalkStats` dropped-dir counters |
| `src/walk/unix.rs` | Unix leaf I/O via `rustix` (statat/getdents); `for_each_entry` returns live entry count + result (partial count on mid-read error) and polls `shutdown` per entry; `ENAMETOOLONG` → component-wise `openat` chain from the root fd |
| `src/walk/fallback.rs` | Non-Unix leaf I/O via `std::fs` |
| `src/interrupt.rs` | SIGINT/SIGTERM/SIGHUP via `signal_hook` (further INT/TERM = immediate `_exit(128+sig)`; HUP never, and stays ignored under `nohup`); SIGQUIT left to default (core dump); `outln!` and the process exit status |
| `src/progress.rs` | `indicatif` spinner |

## Gotchas

- `#[global_allocator]` is `mimalloc`; do not change it without understanding allocation footprint.
- `walk.rs` uses `ahash::AHashSet` for skip-path and visited-path sets.
- `fs-err` wraps `std::fs` globally (`use fs = fs_err`).
- `alert_threshold` must be strictly `< blacklist_threshold` or `main.rs` bails at startup.
- `-o` (one-filesystem, on by default) uses `MetadataExt::dev()` to skip mount points; `-m`/`--cross-filesystem` turns it off. Booleans (`-f`/`-a`/`-o`) are presence flags (no `true`/`false` value).
- Per-filesystem calibration (`walk.rs` `ScanContext`): root fs uses the ratio settled up front; with one-filesystem off (`-m`), each *other* filesystem crossed is calibrated in place on first encounter and cached by `dev` in `calibrate::Calibrator`, one per run and shared by all scan roots; btrfs and tmpfs also share by type, since every subvolume/mount has its own `dev`. Resolved only after the boundary check, so a skipped fs is never written; read-only, unwritable, or failed → `builtin_ratio` for the fs type, else no size-based skipping for it. A failed calibration is retried for the next scan root (`Calibrator::retry_failed`), which may be writable. Only affects the skip decision (descended dirs report exact counts). The scan spinner is owned by `parallel_search` (not `main`) and paused (`ProgressBar::suspend`) while a crossed fs calibrates.
- Skipping and reporting: `classify_dir` skips a subtree **unread** only when the *estimate* exceeds `UNREAD_FACTOR` (10) × blacklist threshold, since opening a true black hole risks an uninterruptible `D`-state hang. Everything else descends with `Decision::Descend { limit }`: the leaf stops one entry past the blacklist threshold, so a poor estimate can't hide a subtree and a filesystem without a ratio still has a cost bound. `report_dir` judges what was counted: exact below the limit, "at least N (about M by size)" past it or when interrupted. M uses the mean length of the names just read (`Listing::mean_name_len` → `Calibration::for_names`, per-fs `entry_size` model), which cuts the name-length error from ±50% to a few percent; the unread skip can't, but even 255-char names stay below `UNREAD_FACTOR` on ext4 and XFS. `-i` ratios have no known name length and are never corrected. Children found before the stop are still walked.
- Offenders are reported once per (dev, ino, size) per scan root (`ScanContext::first_report`); further paths (bind mounts, `-f` symlinks) are only counted in a closing note.
- `-a` (accurate mode) lifts the read limit, and re-reads a skipped directory through the walk's own leaf (`DirInfo::count_entries` → `platform::count_entries`) so `O_NOFOLLOW` semantics match (a mid-scan swap to a symlink errors out instead of counting the wrong tree); mid-read errors there fall back to the estimate.
- **Measured geometry** (Linux 6.12, 100k names, 27 mkfs/mount variants): `builtin_ratio` matches calibration within ~4% on ext2/3/4, XFS, btrfs and tmpfs (5% on XFS with 64k directory blocks), except ext4 without `dir_index` (33 vs 47 B/entry, i.e. a 31% low estimate). ext4 hashes names with a random per-fs seed, so calibration itself varies (45–48) and is much noisier (~20%) at the tests' reduced `FILE_CAP`. Name length dominates everything else: 37-char names read ~50% high, 12-char ones ~40% low, calibrated or not (tmpfs excepted) — hence `UNREAD_FACTOR`.
- **Built-in ratios are the default** (`calibrate::default_ratio`: ext2/3/4, XFS, btrfs, tmpfs, overlayfs, APFS), so a scan there writes nothing. overlayfs reports the backing fs's directory size (46 B/entry on ext4, 41 on XFS → 44 built in); directories merged from several layers show only the top layer's size, which the read limit covers. Pseudo-filesystems (`is_pseudo`) are never calibrated, even with `--calibrate`: a temp dir in cgroupfs leaves a stray cgroup. Calibration runs on any other type (ZFS included: ratio known but unverified) or when `Args::calibrate` is set: `--calibrate`, or implied by `-c`/`-n`/`-t`. `-i` beats both. Process-level tests that need calibration must pass `--calibrate`.
- Calibration creates files in **geometric** batches (initial floor 1 000, doubling) always up to `cap 50 000` (no early stop), **in order, not in parallel** — both for reproducibility across runs (a prior adaptive stop + parallel creation made successive results disagree). `-c` is the initial-batch floor, `-n` sets filename length (default 24, padded so per-entry cost is representative). `fit_calibration` least-squares-fits **only the upper-N half** of samples → asymptotic per-entry cost + overhead. **No fill-factor correction**: a former ÷0.75 made estimates read 25% low. Measured at 150k entries, the raw slope is within ~3% on ext4 (even 50% churned; htree leaves are ~70% full in calibration too) and exact on tmpfs/APFS; XFS is linear to 100k, then sequential names use more. Degenerate filesystems (no large-N growth, slope ≤ 0.5) disable flagging. Read-only (`is_read_only`), unwritable, or failed calibration degrades to the built-in ratio or `Calibration::DISABLED` — for the root path too, never fatal; only bad `-t` input is (unreadable metadata, or a `-t` dir on a different device than the scan root, which would fit the wrong fs). (`FILE_CAP` is lowered under `#[cfg(test)]` to keep tests fast.)
- Filesystem-loop detection in `engine.rs` is an unconditional `(dev,ino)` ancestor chain: symlink cycles under `-f` *and* bind mounts nested in their own source (same dev+ino, no symlink involved) both resolve to an ancestor. A chain, not a global set — non-cyclic aliases of one directory are still walked per path, like `find(1)`.
- Print with `outln!`, never `println!`: SIGPIPE stays ignored, so `println!` would panic on a closed stdout, and `SIG_DFL` would kill the process — either strands 50k calibration files in the scanned directory. `outln!` turns a write failure into a normal shutdown. Interrupted runs exit 128+signo via `interrupt::exit_status`.
- `-x N` is a **total** thread budget: `engine.rs` spawns N−1 walk workers, one thread reserved for coordination (calibration, output, progress). Deliberate and documented in `--help`/man — do not "fix" the off-by-one.
- Under `-f`, a dangling or self-looping symlink is not a failure (`engine.rs` `is_dangling`).
- stat/open failures drop a directory **and its subtree**, mid-enumeration read errors leave it under-counted, and loop-guard cuts skip cyclic paths — all are counted in `WalkStats` (`stat_errors`/`open_errors`/`read_errors`/`loop_hits`) and summarised at scan end — a scanner must not under-report silently. Shutdown is polled per `getdents` entry in the leaf (files never reach the engine callback, and black holes are file-heavy), so SIGINT latency is bounded by one entry, not one directory.
- Path-taking args (`<PATH>`, `-s`) are parsed from raw `OsStr` — non-UTF-8 roots are legal on Linux (untestable on macOS: APFS rejects non-UTF-8 filenames with EILSEQ).
- `Cargo.lock` is committed (binary crate, reproducible releases).
- Search roots are settled up front by `main.rs` `scan_roots`, which also checks `-t` against every root, and deduped by **subsumption** (`is_subsumed`, canonicalized): a root nested in an earlier one is skipped, unless one-filesystem mode is on and a mount point lies between them (the earlier walk stopped there). `-s` matching is literal post-normalisation — under `-f`, a dir reached through a symlink matches by the reached-through path, not the target.
- Non-unix fallback (`walk/fallback.rs`): the crate does compile off-unix (verified via `cargo check --target x86_64-pc-windows-msvc` with mimalloc temporarily excised — its C build needs a cross toolchain, not a code issue). Limitations: `compat::dev` = 0 (one-filesystem and the `-t` device check inert), `compat::dir_size` = `len()` (calibration goes degenerate → flagging disabled), `ino=path_hash` (collision → false loop-guard positive under `-f`), no dirfd API in stable std (no >`PATH_MAX` traversal).
- >`PATH_MAX` traversal: queued tasks hold **no fds** (a wide tree must not exhaust `RLIMIT_NOFILE`); the walk holds exactly one fd — the scan root, opened once in `walk_dirs` (`RootCtx`). Only on `ENAMETOOLONG` does the unix leaf `openat`-walk component-by-component from that root fd (O(depth) transient opens per deep dir; intermediates use `O_PATH` on Linux, `O_RDONLY|O_DIRECTORY` elsewhere — macOS has no `O_PATH`, so transit dirs need **read permission** there). Fast path is unchanged: 1 `statat` + 1 `openat` per dir. Non-unix fallback has no dirfd API → deep dirs keep failing into `WalkStats`. A >`PATH_MAX` *root* can't anchor (its own fd open fails) → counted, documented limitation.
- `tests/cli.rs` holds process-level tests (signals, closed stdout, calibration count); everything else is unit-tested in place.
- Idle workers sleep 1 ms once `Backoff` completes (`engine.rs` `idle`); `snooze` alone spins a core per worker while one reads a huge directory.
- **I/O-bound, not CPU-bound.** Runtime is dominated by per-directory `stat` + `readdir` syscalls; profiling shows ~95 % of cold-cache wall time blocked on disk and ~77 % kernel even warm, with the core heuristic below the noise floor. Don't micro-optimize the per-dir arithmetic — the only real levers are reducing syscalls (the `Decision::Skip` on blacklisted subtrees) and the walk framework. Measure (perf/flamegraph) before optimizing.
