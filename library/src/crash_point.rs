//! Test-only crash points: every step of an update that changes the disk
//! calls [`crash_point`] right after it. A test run with
//! `SHOREBIRD_TEST_CRASH_AT=<n>` aborts the process at the n-th call, as
//! `kill -9` would: nothing after that step runs, no cleanup, no unwinding.
//! Points are numbered by the order they are reached, so a disk step added
//! later is covered by tests that loop over every point without a list to
//! keep up to date. Production builds compile this to nothing.

#[cfg(test)]
pub const CRASH_AT_ENV: &str = "SHOREBIRD_TEST_CRASH_AT";

/// The process stops dead here when a test asks for this point.
#[cfg(test)]
pub fn crash_point(step: &str) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static REACHED: AtomicUsize = AtomicUsize::new(0);
    let Ok(at) = std::env::var(CRASH_AT_ENV) else {
        return;
    };
    let n = REACHED.fetch_add(1, Ordering::SeqCst) + 1;
    if at.parse::<usize>().ok() == Some(n) {
        eprintln!("crash point {n}: {step}");
        std::process::abort();
    }
}

#[cfg(not(test))]
#[inline(always)]
pub fn crash_point(_step: &str) {}

/// How many bytes each body write covers in tests, so a download crosses
/// several crash points whatever chunks the transport delivers.
#[cfg(test)]
pub const BODY_WRITE_SIZE: usize = 8;
#[cfg(not(test))]
pub const BODY_WRITE_SIZE: usize = usize::MAX;
