# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```sh
# Build
cargo build
cargo build --release

# Run all tests
cargo test

# Run a single test (tests are nested: mod tests > mod <fn-under-test>)
cargo test get_inode_ratio::returns_zero_on_shutdown
cargo test parallel_search::skip_path_skips_only_listed_dirs

# Lint (lint levels live in Cargo.toml [lints]; the flag is belt-and-suspenders)
cargo clippy -- -D warnings

# Format (rustfmt.toml enforces max_width=79)
cargo fmt

# Check formatting without modifying
cargo fmt -- --check

# Regenerate the man page after editing man/findlargedir.1.scd
scdoc < man/findlargedir.1.scd > man/findlargedir.1

# Benchmark findlargedir vs GNU find (Criterion, harness = false)
# Heavy: shallow-clones the Linux kernel into benches/linux_root on first run.
# Set BENCH_WALK_DIR to reuse a checkout; shorten a run with --measurement-time.
# Two groups: walk_linux_kernel (warm) and walk_linux_kernel_cold (drops caches
# via /proc/sys/vm/drop_caches each run — needs root, else skipped with a warning).
cargo bench --bench walk
cargo bench --bench walk -- --measurement-time 20
cargo bench --bench walk -- walk_linux_kernel_cold   # cold-cache group only (root)
```

`edition = "2024"`, `rust-version = "1.88.0"` (MSRV). There is **no** `rust-toolchain.toml` — the toolchain is not pinned, so pin it manually if building elsewhere. Lint levels are centralized in `Cargo.toml`'s `[lints]` table (`clippy::all = deny`, `clippy::pedantic = warn`, `clippy::redundant_clone = deny`, `nonstandard_style = deny`).

The man page is authored in `man/findlargedir.1.scd` ([scdoc](https://git.sr.ht/~sircmpwn/scdoc) markup); the generated roff `man/findlargedir.1` is committed and bundled into release archives via `dist-workspace.toml`'s `include`. Its `OPTIONS`/`EXAMPLES` sections are hand-maintained, so **keep them in sync with `args.rs`'s `print_help` and the README** when adding or changing flags, then regenerate with the command above.

A sibling `AGENTS.md` carries the same guidance in condensed form; keep the two in sync when editing either.

## Architecture

`findlargedir` is a single-binary CLI tool that scans filesystems for "black hole" directories — directories with an extremely large number of entries that cause performance problems. It avoids doing expensive full `readdir` passes by using inode-size heuristics.

### Two-phase operation

**Phase 1 — Calibration (`src/calibrate.rs`)**
On ext2/3/4, XFS, btrfs, tmpfs, overlayfs and APFS a built-in ratio is used (`default_ratio`) and nothing is written. Kernel pseudo-filesystems (`is_pseudo`) are never calibrated. Everything below applies to other filesystems, or when calibration is requested with `--calibrate` (implied by `-c`, `-n`, `-t`).

Creates empty files on the target filesystem in **geometrically growing** batches — the first batch is a floor of 1 000 (`-c` raises it) and each subsequent batch doubles — re-`stat`ing the temp directory after each batch, always sampling the full fixed schedule up to a 50 000-file cap (`FILE_CAP`). Geometric spacing makes the samples span the large-N range the ratio is later extrapolated onto, instead of clustering at low N. Two choices make the result **reproducible across runs** (an earlier adaptive early-stop and parallel creation made successive calibrations disagree): the schedule is fixed (no data-dependent early stop, which varied which regime got fit), and files are created **in order, not in parallel** (parallel insertion order jittered the htree layout, hence the per-`N` size, by a few percent). Files are named zero-padded to `calibration_name_length` (`-n`, default 24) so per-entry cost reflects representative entries rather than the minimal-name floor (which biased estimates high → false positives). A least-squares fit (`fit_calibration`) **over the upper-N half of the samples** gives the **asymptotic marginal** bytes-per-entry (slope) and **fixed overhead** (intercept). The slope is used as measured: a former ÷0.75 fill-factor correction made estimates read 25% low, because htree places entries by hash and calibration leaves are already ~70% full like real ones (measured: raw slope within ~3% at 150k entries on ext4, even 50% churned; exact on tmpfs/APFS). The result is a `Calibration`. Fitting only the large-N window keeps the cheap first blocks (htree linear→hashed transition, block-size rounding) from skewing the slope used for million-entry directories. A filesystem whose large-N directory size never grows is detected (slope ≤ 0.5) and reported, with flagging disabled (`per_entry = 0`, the same sentinel as a shutdown mid-calibration). Calibration can be skipped with `-i <ratio>` (per-entry only, overhead 0) or pointed at a custom dir with `-t`. `classify_dir` guards against the zero-`per_entry` divide.

**Phase 2 — Parallel walk (`src/walk.rs`)**
Uses a custom `crossbeam-deque` work-stealing engine (`src/walk/engine.rs`, adapted from the sibling `minifind` project) to walk the filesystem in parallel, visiting directories only; a dedicated thread prints periodic progress (`-p`). The size estimate is split into two roles:

- **Skip decision (estimate, pre-read), in `classify_dir`:** a subtree whose estimated `(dir_size − overhead) / per_entry` exceeds `UNREAD_FACTOR` (10) × `blacklist_threshold` is **skipped** unread (`Decision::Skip`) and reported red from the estimate, because opening a true black hole is the cost we refuse to pay (`getdents` on a multi-million-entry dir can wedge in uninterruptible `D` state). The factor exists because the estimate is coarse: name length alone moves it by about ±50%, and a wrong skip hides the whole subtree.
- **Reporting (counted), in `report_dir`:** every other directory is descended with `Decision::Descend { limit }`; the leaf `for_each_entry` stops one entry past `blacklist_threshold` (default 100 000). Below the limit the count is **exact**, harvested for free from the `getdents` pass that finds subdirectories; past it, or when interrupted, it is labelled "at least N (about M by size)", where M is corrected for the mean length of the names read (`Calibration::for_names`). `offender_tier` flags yellow above `alert_threshold` (default 10 000) or red above `blacklist_threshold`. The limit also bounds the cost on filesystems without a usable ratio. An offender reached by several paths (bind mounts, `-f`) is reported once (`ScanContext::first_report`).

`main.rs` bails at startup if `alert_threshold >= blacklist_threshold`.

Accurate mode (`-a`) lifts the read limit and gets skipped directories counted in full, a cost the caller opts into.

### Module layout

| File | Responsibility |
|---|---|
| `src/main.rs` | CLI entry point; validates and dedupes all roots up front (`scan_roots`), then loops over them, orchestrates calibration + walk |
| `src/args.rs` | `lexopt` hand-rolled arg parsing (`Args::from_parser` loop) + path/thread validation + hand-maintained `--help`/`--version` |
| `src/calibrate.rs` | Batch calibration + `fit_calibration` regression; `Calibrator` caches a `Calibration` per device for the whole run and falls back to `builtin_ratio` |
| `src/walk.rs` | `parallel_search` policy: `classify_dir` (estimate skip decision) + `report_dir`/`offender_tier` (exact reporting) + `print_offender` |
| `src/walk/engine.rs` | `crossbeam-deque` work-stealing scheduler; `walk_dirs` (`classify` + `report` callbacks) + `Decision`/`DirInfo` |
| `src/walk/unix.rs` | Unix leaf I/O via `rustix` (statat/getdents); `for_each_entry` returns the live entry count |
| `src/walk/fallback.rs` | Non-Unix leaf I/O via `std::fs` |
| `src/interrupt.rs` | SIGINT/SIGTERM/SIGHUP handler via `signal_hook`; `outln!` (use instead of `println!`: a closed stdout becomes a clean shutdown) and the exit status |
| `src/progress.rs` | `indicatif` spinner helper |

### Key design decisions

- **`mimalloc`** is set as `#[global_allocator]` for allocation performance.
- **`ahash::AHashSet`** is used for the skip-path and visited-path sets (non-cryptographic, fast).
- **`fs-err`** wraps `std::fs` to add path context to IO errors automatically.
- Shutdown is coordinated via a shared `Arc<AtomicBool>` checked at each walk step and in calibration loops.
- One-filesystem mode (`-o`, default on) uses `MetadataExt::dev()` comparisons to detect mount boundaries.
- **Per-filesystem calibration** (`walk.rs`'s `ScanContext`, `calibrate.rs`'s `Calibrator`): the scan-root fs uses the ratio settled up front (no locking, the common path); when one-filesystem is off (`-m`/`--cross-filesystem`) and the walk crosses into another filesystem, that fs gets its built-in ratio or is calibrated *in place* on first encounter and cached by device id for the whole run, across scan roots (btrfs and tmpfs also by type, as every subvolume/mount has its own device id). Different filesystems have very different per-entry geometry (e.g. ext4 ~47 B/entry vs tmpfs 20 B/entry), so reusing the root's ratio everywhere mis-estimates foreign dirs. Resolution happens *after* the boundary check, so a skipped foreign fs is never written to. The scan progress spinner (created and owned by `parallel_search`, not `main`) is paused via `ProgressBar::suspend` while a crossed filesystem calibrates, so the calibration's own messages and spinner render cleanly. A **read-only** filesystem is detected up front (`calibrate::is_read_only`, via `statvfs` mount flags) and calibration is skipped rather than attempted-and-failed; that, an unwritable fs or a failed calibration falls back to `builtin_ratio` for known filesystem types, else disables size-based skipping (`per_entry = 0`). Failures are retried for the next scan root, which may be writable. The same path serves the scan root, so a read-only root does not abort the run. Note this only affects the skip decision and its estimate — descended dirs are judged on what was counted regardless of fs.
- **Measured geometry** (Linux 6.12, 100k names, 27 mkfs/mount variants): `builtin_ratio` matches calibration within ~4% on ext2/3/4, XFS, btrfs and tmpfs (5% on XFS with 64k directory blocks), except ext4 without `dir_index` (33 vs 47 B/entry, i.e. a 31% low estimate). ext4 hashes names with a random per-fs seed, so calibration itself varies (45–48) and is much noisier (~20%) at the tests' reduced `FILE_CAP`. Name length dominates everything else: 37-char names read ~50% high, 12-char ones ~40% low, calibrated or not (tmpfs excepted) — hence `UNREAD_FACTOR`.

### Performance profile (I/O-bound, not CPU-bound)

The tool's runtime is dominated by **filesystem I/O** — one `stat` per directory plus `readdir`/`getdents` traversal — not by its own computation. Profiling a 183 k-directory traversal confirmed this (measured with the previous `ignore`-based walker; the conclusion still holds for the current engine):
- **Cold cache:** ~95 % of wall time blocked on disk (≈4 % CPU); our own code is ~0.5 % of wall time.
- **Warm cache (no disk waits):** still ~77 % kernel syscall handling vs ~17 % in our binary, and that 17 % is mostly walker path bookkeeping + allocator/`Arc` churn. The core heuristic (the `(size − overhead) / per_entry` division, threshold checks, `AHashSet` lookup, `AtomicU64` increment) is below the profiler's noise floor.

**Implication for changes:** micro-optimizing the per-directory arithmetic or hot path (branchless tricks, SoA, lock-free sharding, manual inlining) buys nothing measurable here — there is no CPU time there to reclaim. The only levers that move the needle are *reducing syscalls/seeks* (the `Decision::Skip` on blacklisted subtrees is the big one) and, in the warm case, the choice of walk framework. Follow Chapter 3's rule — measure (e.g. `perf record` / flamegraph on a real tree) before optimizing.

### Release / distribution

Releases are built with `cargo-dist` (v0.31.0). The `dist-workspace.toml` and `.github/workflows/release.yml` are autogenerated by dist. To publish, push a semver tag (`v0.x.y`).
