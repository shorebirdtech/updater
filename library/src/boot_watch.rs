//! Tells a crash from a kill when a process dies while booting a patch.
//!
//! The boot breadcrumb (`currently_booting_patch`) says a process died
//! booting a patch, not why. An OS kill (Android's low-memory killer, a
//! swipe-away, iOS jetsam or its launch watchdog) arrives as `SIGKILL`, which
//! no handler sees; a crash arrives as a signal we can catch. While a patch
//! boots, a fatal signal writes a small record to `boot_crash.txt` in the
//! storage dir before the previous handler runs. At the next init, a
//! breadcrumb with a record for the same boot is a crash; one without is a
//! death we couldn't classify (a kill, or a crash our handler never saw), which
//! gets a limited number of retries (`MAX_BOOT_RETRIES` in
//! `cache/lifecycle.rs`).
//!
//! Signal handlers are installed only on Unix and chain to the previous ones
//! (see `crash_reporting::unix_signals`). Elsewhere nothing is ever recorded,
//! so every boot death there is unclassified.
//!
//! The record is plain text so fixture cases can write and read it:
//! `v1 patch=<n> boot_started_at=<unix seconds> signal=<n>\n`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// File name under `app_storage_dir` for the boot crash record.
pub const BOOT_CRASH_FILE_NAME: &str = "boot_crash.txt";

/// The patch whose boot is watched; 0 when none (patch numbers start at 1).
static WATCHED_PATCH: AtomicU64 = AtomicU64::new(0);

/// `boot_started_at` of the watched boot, so a record names one boot.
static WATCHED_BOOT_STARTED_AT: AtomicU64 = AtomicU64::new(0);

/// Path of the record as a C string, for the signal handler to read without
/// locks. Set by [`watch`]; a replaced path is leaked, never freed, so a
/// handler still holding it reads valid memory. One per storage dir, so one
/// per process outside tests.
#[cfg(unix)]
static RECORD_PATH: std::sync::atomic::AtomicPtr<libc::c_char> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Path of the record on platforms without the handler, for
/// [`testing_record_fatal_signal`].
#[cfg(all(not(unix), any(test, feature = "test-hooks")))]
static TEST_RECORD_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Returns `{storage_dir}/boot_crash.txt`.
pub fn boot_crash_path(storage_dir: &Path) -> PathBuf {
    storage_dir.join(BOOT_CRASH_FILE_NAME)
}

/// A fatal signal recorded while a patch was booting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootCrashRecord {
    pub patch: usize,
    pub boot_started_at: u64,
    pub signal: u32,
}

impl BootCrashRecord {
    /// Whether this record is for the boot the breadcrumb names.
    pub fn is_for(&self, patch: usize, boot_started_at: Option<u64>) -> bool {
        self.patch == patch && Some(self.boot_started_at) == boot_started_at
    }

    fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split_ascii_whitespace();
        if fields.next()? != "v1" {
            return None;
        }
        let mut field = |name: &str| -> Option<u64> {
            fields
                .next()?
                .strip_prefix(name)?
                .strip_prefix('=')?
                .parse()
                .ok()
        };
        let patch = usize::try_from(field("patch")?).ok()?;
        let boot_started_at = field("boot_started_at")?;
        let signal = u32::try_from(field("signal")?).ok()?;
        Some(Self {
            patch,
            boot_started_at,
            signal,
        })
    }
}

/// Watches the boot of `patch` in this process: a fatal signal from now until
/// [`stop`] records a crash for it. Installs the (chaining) signal handlers on
/// first use.
pub fn watch(storage_dir: &Path, patch: usize, boot_started_at: Option<u64>) {
    #[cfg(all(not(unix), any(test, feature = "test-hooks")))]
    {
        *TEST_RECORD_PATH.lock().unwrap() = Some(boot_crash_path(storage_dir));
    }
    #[cfg(not(unix))]
    {
        let _ = storage_dir;
        WATCHED_BOOT_STARTED_AT.store(boot_started_at.unwrap_or(0), Ordering::Release);
        WATCHED_PATCH.store(patch as u64, Ordering::Release);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(boot_crash_path(storage_dir).as_os_str().as_bytes())
        else {
            return;
        };
        let current = RECORD_PATH.load(Ordering::Acquire);
        let same =
            !current.is_null() && unsafe { std::ffi::CStr::from_ptr(current) } == path.as_c_str();
        if !same {
            RECORD_PATH.store(path.into_raw(), Ordering::Release);
        }
        WATCHED_PATCH.store(0, Ordering::Release);
        WATCHED_BOOT_STARTED_AT.store(boot_started_at.unwrap_or(0), Ordering::Release);
        WATCHED_PATCH.store(patch as u64, Ordering::Release);
        crate::crash_reporting::install_signal_handlers();
    }
}

/// Stops watching: the boot finished (or paused), so a later signal isn't a
/// death while booting.
pub fn stop() {
    WATCHED_PATCH.store(0, Ordering::Release);
}

/// Reads `{storage_dir}/boot_crash.txt`, if present and valid.
pub fn read_record(storage_dir: &Path) -> Option<BootCrashRecord> {
    let text = std::fs::read_to_string(boot_crash_path(storage_dir)).ok()?;
    BootCrashRecord::parse(&text)
}

/// Removes `{storage_dir}/boot_crash.txt`, if present.
pub fn clear_record(storage_dir: &Path) {
    let path = boot_crash_path(storage_dir);
    if path.exists() {
        if let Err(err) = std::fs::remove_file(&path) {
            shorebird_warn!("Failed to remove {:?}: {:?}", path, err);
        }
    }
}

/// Called from the signal handler, before the previous handler runs, for
/// every fatal signal. Async-signal-safe: atomics, a stack buffer, and
/// `open`/`write`/`close`. Writing before chaining errs toward today's
/// behavior: if the previous handler recovers, the boot either succeeds (the
/// record is never read) or dies later and is blamed on the patch.
#[cfg(unix)]
pub(crate) fn record_fatal_signal(sig: libc::c_int) {
    let patch = WATCHED_PATCH.load(Ordering::Acquire);
    if patch == 0 {
        return;
    }
    let boot_started_at = WATCHED_BOOT_STARTED_AT.load(Ordering::Acquire);
    let path = RECORD_PATH.load(Ordering::Acquire);
    if path.is_null() {
        return;
    }
    let mut buf = [0u8; 96];
    let len = format_record(&mut buf, patch, boot_started_at, sig.max(0) as u64);
    unsafe {
        // The handler we chain to may read errno; leave it as the fault left it.
        let errno = errno_location();
        let saved_errno = *errno;
        let fd = libc::open(
            path,
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        );
        if fd >= 0 {
            libc::write(fd, buf.as_ptr().cast(), len);
            libc::close(fd);
        }
        *errno = saved_errno;
    }
}

/// This thread's `errno`.
#[cfg(unix)]
unsafe fn errno_location() -> *mut libc::c_int {
    #[cfg(any(target_os = "android", target_os = "netbsd", target_os = "openbsd"))]
    return libc::__errno();
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    return libc::__error();
    #[cfg(any(target_os = "linux", target_os = "emscripten"))]
    return libc::__errno_location();
}

/// Writes the record into `buf` without allocating; returns its length.
#[cfg(any(unix, test, feature = "test-hooks"))]
fn format_record(buf: &mut [u8; 96], patch: u64, boot_started_at: u64, signal: u64) -> usize {
    let mut len = 0;
    let mut push = |bytes: &[u8]| {
        let n = bytes.len().min(buf.len() - len);
        buf[len..len + n].copy_from_slice(&bytes[..n]);
        len += n;
    };
    let mut digits = [0u8; 20];
    let mut decimal = |mut v: u64| -> ([u8; 20], usize) {
        let mut i = digits.len();
        loop {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        let mut out = [0u8; 20];
        let n = digits.len() - i;
        out[..n].copy_from_slice(&digits[i..]);
        (out, n)
    };
    let (d, n) = decimal(patch);
    push(b"v1 patch=");
    push(&d[..n]);
    let (d, n) = decimal(boot_started_at);
    push(b" boot_started_at=");
    push(&d[..n]);
    let (d, n) = decimal(signal);
    push(b" signal=");
    push(&d[..n]);
    push(b"\n");
    len
}

/// Resets the watch between tests.
#[cfg(any(test, feature = "test-hooks"))]
pub fn reset_for_test() {
    stop();
    WATCHED_BOOT_STARTED_AT.store(0, Ordering::Release);
}

/// What the signal handler does for a fatal `signal` now: records a crash if
/// a boot is watched. Platforms without the handler write the same record, so
/// fixture cases can say "the process crashed here" on every platform.
#[cfg(any(test, feature = "test-hooks"))]
pub fn testing_record_fatal_signal(signal: i32) {
    #[cfg(unix)]
    record_fatal_signal(signal);
    #[cfg(not(unix))]
    {
        let patch = WATCHED_PATCH.load(Ordering::Acquire);
        let path = TEST_RECORD_PATH.lock().unwrap().clone();
        if let (true, Some(path)) = (patch != 0, path) {
            let mut buf = [0u8; 96];
            let started = WATCHED_BOOT_STARTED_AT.load(Ordering::Acquire);
            let len = format_record(&mut buf, patch, started, signal.max(0) as u64);
            std::fs::write(path, &buf[..len]).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_record() {
        let record =
            BootCrashRecord::parse("v1 patch=2 boot_started_at=1700000000 signal=11\n").unwrap();
        assert_eq!(
            record,
            BootCrashRecord {
                patch: 2,
                boot_started_at: 1_700_000_000,
                signal: 11
            }
        );
        assert!(record.is_for(2, Some(1_700_000_000)));
        assert!(!record.is_for(1, Some(1_700_000_000)));
        assert!(!record.is_for(2, Some(1_700_000_001)));
        assert!(!record.is_for(2, None));
    }

    #[test]
    fn rejects_bad_records() {
        for text in [
            "",
            "v2 patch=2 boot_started_at=1 signal=11",
            "v1 patch=x boot_started_at=1 signal=11",
            "v1 boot_started_at=1 patch=2 signal=11",
            "v1 patch=2 boot_started_at=1",
            "v1 patch=2 boot_started_at=1 signal=99999999999",
        ] {
            assert_eq!(BootCrashRecord::parse(text), None, "{text:?}");
        }
    }

    /// A real signal, delivered in a forked child: the handler writes the
    /// record for the watched boot, then chains to the default action, so the
    /// child still dies of the signal.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn fatal_signal_while_watching_records_and_still_kills() {
        for sig in [libc::SIGSEGV, libc::SIGABRT, libc::SIGTRAP, libc::SIGILL] {
            let tmp = tempfile::TempDir::new().unwrap();
            watch(tmp.path(), 3, Some(1_700_000_042));
            let pid = unsafe { libc::fork() };
            if pid == 0 {
                unsafe {
                    if sig == libc::SIGSEGV {
                        // A real fault: the test harness's own SIGSEGV handler
                        // (chained after ours) returns from a raised one, but a
                        // fault repeats once it restores the default action.
                        std::ptr::write_volatile(std::ptr::without_provenance_mut::<u8>(8), 1);
                    } else {
                        libc::raise(sig);
                    }
                    libc::_exit(0);
                }
            }
            stop();
            assert!(pid > 0);
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
            assert!(libc::WIFSIGNALED(status), "signal {sig}: child exited");
            assert_eq!(libc::WTERMSIG(status), sig);
            let record = read_record(tmp.path()).expect("record written");
            assert_eq!(
                record,
                BootCrashRecord {
                    patch: 3,
                    boot_started_at: 1_700_000_042,
                    signal: sig as u32
                }
            );
            clear_record(tmp.path());
            assert!(read_record(tmp.path()).is_none());
        }
    }

    /// Outside a watched boot the handler writes nothing.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn fatal_signal_after_stop_records_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        watch(tmp.path(), 3, Some(1));
        stop();
        testing_record_fatal_signal(libc::SIGSEGV);
        assert!(!boot_crash_path(tmp.path()).exists());
    }

    #[test]
    fn formats_what_it_parses() {
        let mut buf = [0u8; 96];
        let len = format_record(&mut buf, 12, 1_700_000_123, 6);
        let text = std::str::from_utf8(&buf[..len]).unwrap();
        assert_eq!(text, "v1 patch=12 boot_started_at=1700000123 signal=6\n");
        let len = format_record(&mut buf, u64::MAX, 0, 0);
        let parsed = BootCrashRecord::parse(std::str::from_utf8(&buf[..len]).unwrap());
        // usize::MAX patch numbers only parse where usize is 64 bits.
        if usize::BITS == 64 {
            assert_eq!(parsed.unwrap().boot_started_at, 0);
        }
    }
}
