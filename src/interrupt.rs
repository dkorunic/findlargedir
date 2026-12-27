// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
//
// SPDX-License-Identifier: MIT

use std::fmt::Arguments;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Error};
#[cfg(unix)]
use signal_hook::consts::SIGHUP;
use signal_hook::consts::{SIGINT, SIGTERM};

/// Exit status of a run stopped early, 0 while none has been requested. The
/// first cause wins.
static EXIT_STATUS: AtomicU8 = AtomicU8::new(0);

/// The run's shutdown flag, so a dead stdout can stop the scan from any thread.
static SHUTDOWN: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Status `main` must exit with: 128+signo after a signal (SIGPIPE's number for
/// a closed stdout), 1 after any other stdout failure, 0 for a complete run.
pub fn exit_status() -> u8 {
    EXIT_STATUS.load(Ordering::SeqCst)
}

// Async-signal-safe: a single atomic operation.
fn record_exit_status(status: u8) {
    let _ = EXIT_STATUS.compare_exchange(
        0,
        status,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
}

/// Wires SIGINT/SIGTERM/SIGHUP to flip `shutdown`, giving the calibration and
/// walk loops a single flag to poll for graceful exit. A further SIGINT or
/// SIGTERM exits immediately with status 128+signo — the escape hatch when the
/// scan is wedged and the flag is never observed. SIGHUP never does: a closing
/// terminal can deliver it twice (kernel and shell), and it stays ignored if it
/// was ignored on entry (`nohup`). SIGQUIT is deliberately left unregistered:
/// its default action (terminate with a core dump) stays available for a
/// process stuck in userspace.
///
/// # Errors
/// Fails if a signal handler cannot be registered.
pub fn setup_interrupt_handler(
    shutdown: &Arc<AtomicBool>,
) -> Result<(), Error> {
    let _ = SHUTDOWN.set(shutdown.clone());

    for sig in [SIGINT, SIGTERM] {
        register(sig, shutdown, true)?;
    }
    #[cfg(unix)]
    if !is_ignored(SIGHUP) {
        register(SIGHUP, shutdown, false)?;
    }

    Ok(())
}

fn register(
    sig: i32,
    shutdown: &Arc<AtomicBool>,
    exit_on_repeat: bool,
) -> Result<(), Error> {
    let name = signal_hook::low_level::signal_name(sig).unwrap_or_default();
    let flag = shutdown.clone();
    let status = u8::try_from(128 + sig)?;
    // SAFETY: the action must be async-signal-safe — this is two atomic
    // operations plus, on a repeat signal, libc::_exit. No allocation, no
    // locks, no stdio (flushing stdout from a handler could deadlock on
    // its lock); _exit skips atexit handlers deliberately.
    unsafe {
        signal_hook::low_level::register(sig, move || {
            record_exit_status(status);
            if flag.swap(true, Ordering::SeqCst) && exit_on_repeat {
                libc::_exit(status.into());
            }
        })
    }
    .with_context(|| {
        format!("Unable to register signal handler for {name}/{sig}")
    })?;
    Ok(())
}

#[cfg(unix)]
fn is_ignored(sig: i32) -> bool {
    // SAFETY: a null `act` only queries; `old` is a valid out-pointer, and an
    // all-zero sigaction is a valid value for this plain C struct.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, std::ptr::null(), &raw mut old) == 0
            && old.sa_sigaction == libc::SIG_IGN
    }
}

/// Backs [`outln!`](crate::outln). `println!` panics once stdout is gone, and
/// restoring SIGPIPE's default action would kill the process outright; either
/// strands up to 50k calibration files in the scanned directory. A failed write
/// requests a normal shutdown instead, so `findlargedir / | head` cleans up.
pub fn print_line(line: Arguments) {
    // Unit tests go through println! so the harness can capture the output.
    #[cfg(test)]
    println!("{line}");
    #[cfg(not(test))]
    if let Err(e) = writeln!(io::stdout().lock(), "{line}") {
        stdout_failed(&e);
    }
}

#[cfg_attr(test, allow(dead_code))]
fn stdout_failed(e: &io::Error) {
    if e.kind() == io::ErrorKind::BrokenPipe {
        record_exit_status(128 + 13); // SIGPIPE, as a shell would report it
    } else {
        // eprintln! would panic if stderr is gone too.
        let _ = writeln!(io::stderr(), "findlargedir: stdout: {e}");
        record_exit_status(1);
    }
    if let Some(flag) = SHUTDOWN.get() {
        flag.store(true, Ordering::SeqCst);
    }
}

/// `println!` that survives a closed stdout; see [`print_line`].
///
/// [`print_line`]: crate::interrupt::print_line
#[macro_export]
macro_rules! outln {
    () => { $crate::interrupt::print_line(format_args!("")) };
    ($($arg:tt)*) => { $crate::interrupt::print_line(format_args!($($arg)*)) };
}
