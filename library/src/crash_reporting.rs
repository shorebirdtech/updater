// cspell:words errno ftruncate seqlock
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, AtomicUsize};

/// Maximum stack frames captured per crash report (64 * 8 = 512 bytes of PCs).
pub const MAX_CRASH_FRAMES: usize = 64;

/// Magic header for on-disk `pending_crash.bin` (`SBCR`).
const CRASH_MAGIC: [u8; 4] = *b"SBCR";
const CRASH_RECORD_VERSION: u8 = 1;

const IMAGE_KINDS_OFFSET: usize = 16;
const PC_OFFSETS_OFFSET: usize = IMAGE_KINDS_OFFSET + MAX_CRASH_FRAMES;
const TIMESTAMP_OFFSET: usize = PC_OFFSETS_OFFSET + (MAX_CRASH_FRAMES * 8);

/// Fixed byte size of an `SBCR` v1 binary crash record on disk.
///
/// Layout (little-endian):
/// - `0..4`: magic `"SBCR"`
/// - `4`: version (`1`)
/// - `5`: `frame_count` (`0..=64`)
/// - `6`: `signal` (`u8`, `0` for Dart exceptions)
/// - `7`: reserved (`0`)
/// - `8..12`: `patch_number` (`u32`, `0` for base release)
/// - `12..16`: `exception_class_id` (`i32`, `0` when absent)
/// - `16..80`: `image_kinds` (`[u8; 64]`)
/// - `80..592`: `pc_offsets` (`[u64; 64]`)
/// - `592..600`: `timestamp` (`u64`, Unix seconds, `0` when unavailable)
pub const CRASH_RECORD_SIZE: usize = TIMESTAMP_OFFSET + 8;

/// File name under `app_storage_dir` for the pre-opened crash record.
pub const PENDING_CRASH_FILE_NAME: &str = "pending_crash.bin";

/// Whether crash capture is currently armed for this process.
static CRASH_CAPTURE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Set when `report_crash_from_c_api` records an explicit signal crash
/// (`signal != 0`) so a chained/re-raised signal does not clobber its frames.
/// Non-fatal Dart reports (`signal == 0`) leave this clear so later native
/// signals remain captured for the rest of the process lifetime.
static EXPLICIT_CRASH_RECORDED: AtomicBool = AtomicBool::new(false);

/// Pre-opened file descriptor for async-signal-safe `SBCR` v1 writes on Unix.
#[cfg(unix)]
static CRASH_FD: AtomicI32 = AtomicI32::new(-1);

/// Seqlock generation counter for `pending_crash.bin` writes and recovery
/// truncations. Odd values indicate an operation in progress; even values are
/// quiescent generations.
#[cfg(unix)]
static CRASH_RECORD_GEN: AtomicUsize = AtomicUsize::new(0);

/// Active patch number (0 = base release) for async-signal-safe reads.
static ACTIVE_PATCH_NUMBER: AtomicU32 = AtomicU32::new(0);

struct CaptureState {
    /// Path currently armed (fd open on Unix, or destination path on non-Unix).
    armed_path: Option<PathBuf>,
    /// Storage dir requested by the latest `arm()` call, preserved across
    /// `pause()` so `resume()` can re-arm without reloading updater state.
    enabled_storage_dir: Option<PathBuf>,
    /// True while an add-to-app engine is paused before Dart starts.
    paused: bool,
}

impl CaptureState {
    const fn new() -> Self {
        Self {
            armed_path: None,
            enabled_storage_dir: None,
            paused: false,
        }
    }
}

/// Serializes `arm`/`disarm`/`pause`/`resume` transitions and fd lifecycle.
static CAPTURE_STATE: std::sync::Mutex<CaptureState> = std::sync::Mutex::new(CaptureState::new());

/// Image a captured program counter offset is measured against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum CrashImageKind {
    Release = 1,
    Vmcode = 2,
    Engine = 3,
    Host = 4,
}

impl CrashImageKind {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Release),
            2 => Some(Self::Vmcode),
            3 => Some(Self::Engine),
            4 => Some(Self::Host),
            _ => None,
        }
    }
}

/// One frame of a crash stack: the image and byte offset within that image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashFramePayload {
    pub image_kind: CrashImageKind,
    pub pc_offset: u64,
}

/// Fixed-size, async-signal-safe binary crash record written to a pre-opened
/// file descriptor (`pending_crash.bin`) and read on next boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashRecordV1 {
    pub patch_number: u32,
    pub exception_class_id: i32,
    pub signal: u8,
    pub frame_count: u8,
    pub image_kinds: [u8; MAX_CRASH_FRAMES],
    pub pc_offsets: [u64; MAX_CRASH_FRAMES],
    pub timestamp: u64,
}

impl CrashRecordV1 {
    pub fn to_bytes(&self) -> [u8; CRASH_RECORD_SIZE] {
        let mut buf = [0u8; CRASH_RECORD_SIZE];
        buf[0..4].copy_from_slice(&CRASH_MAGIC);
        buf[4] = CRASH_RECORD_VERSION;
        buf[5] = self.frame_count.min(MAX_CRASH_FRAMES as u8);
        buf[6] = self.signal;
        buf[7] = 0;
        buf[8..12].copy_from_slice(&self.patch_number.to_le_bytes());
        buf[12..16].copy_from_slice(&self.exception_class_id.to_le_bytes());
        buf[IMAGE_KINDS_OFFSET..PC_OFFSETS_OFFSET].copy_from_slice(&self.image_kinds);
        for (i, pc) in self.pc_offsets.iter().enumerate() {
            let off = PC_OFFSETS_OFFSET + (i * 8);
            buf[off..off + 8].copy_from_slice(&pc.to_le_bytes());
        }
        buf[TIMESTAMP_OFFSET..CRASH_RECORD_SIZE].copy_from_slice(&self.timestamp.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < CRASH_RECORD_SIZE {
            return None;
        }
        if buf[0..4] != CRASH_MAGIC || buf[4] != CRASH_RECORD_VERSION {
            return None;
        }
        let frame_count = buf[5].min(MAX_CRASH_FRAMES as u8);
        let signal = buf[6];
        let patch_number = u32::from_le_bytes(buf[8..12].try_into().ok()?);
        let exception_class_id = i32::from_le_bytes(buf[12..16].try_into().ok()?);
        let mut image_kinds = [0u8; MAX_CRASH_FRAMES];
        image_kinds.copy_from_slice(&buf[IMAGE_KINDS_OFFSET..PC_OFFSETS_OFFSET]);
        let mut pc_offsets = [0u64; MAX_CRASH_FRAMES];
        for (i, slot) in pc_offsets.iter_mut().enumerate() {
            let off = PC_OFFSETS_OFFSET + (i * 8);
            *slot = u64::from_le_bytes(buf[off..off + 8].try_into().ok()?);
        }
        let timestamp =
            u64::from_le_bytes(buf[TIMESTAMP_OFFSET..CRASH_RECORD_SIZE].try_into().ok()?);
        Some(Self {
            patch_number,
            exception_class_id,
            signal,
            frame_count,
            image_kinds,
            pc_offsets,
            timestamp,
        })
    }

    /// Valid frames with known image kinds and 32-bit offsets.
    pub fn frames(&self) -> Vec<CrashFramePayload> {
        let count = usize::from(self.frame_count).min(MAX_CRASH_FRAMES);
        (0..count)
            .filter_map(|i| {
                let image_kind = CrashImageKind::from_u8(self.image_kinds[i])?;
                let pc_offset = self.pc_offsets[i];
                if pc_offset > u64::from(u32::MAX) {
                    return None;
                }
                Some(CrashFramePayload {
                    image_kind,
                    pc_offset,
                })
            })
            .collect()
    }

    /// Computes `sha256(release_version + patch_number + pcs)` as lowercase hex
    /// for local and server deduplication.
    pub fn dedup_hash(&self, release_version: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(release_version.as_bytes());
        hasher.update(b":");
        hasher.update(self.patch_number.to_le_bytes());
        hasher.update(b":");
        for frame in self.frames() {
            hasher.update([frame.image_kind as u8]);
            hasher.update(frame.pc_offset.to_le_bytes());
        }
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    pub fn exception_class_id_opt(&self) -> Option<i32> {
        (self.exception_class_id != 0).then_some(self.exception_class_id)
    }

    pub fn signal_opt(&self) -> Option<u8> {
        (self.signal != 0).then_some(self.signal)
    }

    pub fn timestamp_opt(&self) -> Option<u64> {
        (self.timestamp != 0).then_some(self.timestamp)
    }
}

/// Returns `{storage_dir}/pending_crash.bin`.
pub fn pending_crash_path(storage_dir: &Path) -> PathBuf {
    storage_dir.join(PENDING_CRASH_FILE_NAME)
}

/// Updates the active patch number read by the async-signal-safe handler.
pub fn set_active_patch_number(patch_number: u32) {
    ACTIVE_PATCH_NUMBER.store(patch_number, Ordering::Relaxed);
}

/// Returns whether crash capture is currently armed.
pub fn is_armed() -> bool {
    CRASH_CAPTURE_ENABLED.load(Ordering::Acquire)
}

/// Returns whether crash capture is armed or intentionally paused while an
/// add-to-app engine has not launched Dart yet.
pub fn is_armed_or_paused() -> bool {
    if is_armed() {
        return true;
    }
    CAPTURE_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .paused
}

/// Pre-opens `{storage_dir}/pending_crash.bin` for async-signal-safe writes and
/// installs chaining POSIX signal handlers on Unix.
///
/// While an add-to-app engine is paused ([`pause`]), records `storage_dir` as
/// opted in without arming capture until [`resume`] is called.
///
/// No-op when already armed for the same path so repeated patch checks never
/// close a file descriptor a concurrent crash write or signal handler could use.
pub fn arm(storage_dir: &Path) {
    let mut state = CAPTURE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.enabled_storage_dir = Some(storage_dir.to_path_buf());
    if state.paused {
        return;
    }
    arm_locked(&mut state, storage_dir);
}

fn arm_locked(state: &mut CaptureState, storage_dir: &Path) {
    let path = pending_crash_path(storage_dir);
    #[cfg(unix)]
    {
        if CRASH_CAPTURE_ENABLED.load(Ordering::Acquire)
            && CRASH_FD.load(Ordering::Acquire) >= 0
            && state.armed_path.as_ref() == Some(&path)
            && path.exists()
        {
            return;
        }
    }
    #[cfg(not(unix))]
    {
        if CRASH_CAPTURE_ENABLED.load(Ordering::Acquire) && state.armed_path.as_ref() == Some(&path)
        {
            return;
        }
    }

    if let Err(err) = std::fs::create_dir_all(storage_dir) {
        shorebird_warn!("Failed to create storage dir for crash capture: {:?}", err);
        return;
    }
    #[cfg(unix)]
    {
        match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
        {
            Ok(file) => {
                use std::os::unix::io::IntoRawFd;
                let new_fd = file.into_raw_fd();
                let old_fd = CRASH_FD.swap(new_fd, Ordering::AcqRel);
                CRASH_RECORD_GEN.fetch_add(2, Ordering::AcqRel);
                if old_fd >= 0 {
                    unsafe { libc::close(old_fd) };
                }
                state.armed_path = Some(path);
                EXPLICIT_CRASH_RECORDED.store(false, Ordering::Release);
                crate::crash_stack::refresh_images();
                CRASH_CAPTURE_ENABLED.store(true, Ordering::Release);
                unix_signals::install();
            }
            Err(err) => {
                shorebird_warn!("Failed to pre-open {:?} for crash capture: {:?}", path, err);
            }
        }
    }
    #[cfg(not(unix))]
    {
        state.armed_path = Some(path);
        EXPLICIT_CRASH_RECORDED.store(false, Ordering::Release);
        CRASH_CAPTURE_ENABLED.store(true, Ordering::Release);
    }
}

/// Disarms crash capture, closes any pre-opened descriptor, and removes any
/// pending crash file on disk.
pub fn disarm(storage_dir: &Path) {
    let mut state = CAPTURE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.enabled_storage_dir = None;
    disarm_locked(&mut state, Some(storage_dir));
}

/// Temporarily disarms crash capture while an add-to-app engine is paused
/// before running Dart, preserving the opted-in storage dir so [`resume`]
/// re-arms capture once Dart starts.
pub fn pause() {
    let mut state = CAPTURE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.paused = true;
    disarm_locked(&mut state, None);
}

/// Clears the paused state and re-arms crash capture if the app has opted in.
pub fn resume() {
    let mut state = CAPTURE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.paused = false;
    if let Some(storage_dir) = state.enabled_storage_dir.clone() {
        arm_locked(&mut state, &storage_dir);
    }
}

fn disarm_locked(state: &mut CaptureState, storage_dir: Option<&Path>) {
    CRASH_CAPTURE_ENABLED.store(false, Ordering::Release);
    EXPLICIT_CRASH_RECORDED.store(false, Ordering::Release);
    let prev_path = state.armed_path.take();
    #[cfg(unix)]
    {
        let old_fd = CRASH_FD.swap(-1, Ordering::AcqRel);
        CRASH_RECORD_GEN.fetch_add(2, Ordering::AcqRel);
        if old_fd >= 0 {
            unsafe { libc::close(old_fd) };
        }
    }
    if let Some(path) = storage_dir.map(pending_crash_path).or(prev_path) {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Resets process-global crash capture state between tests.
#[cfg(any(test, feature = "test-hooks"))]
pub fn reset_for_test() {
    let mut state = CAPTURE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    CRASH_CAPTURE_ENABLED.store(false, Ordering::Release);
    EXPLICIT_CRASH_RECORDED.store(false, Ordering::Release);
    ACTIVE_PATCH_NUMBER.store(0, Ordering::Relaxed);
    state.armed_path = None;
    state.enabled_storage_dir = None;
    state.paused = false;
    #[cfg(unix)]
    {
        let old_fd = CRASH_FD.swap(-1, Ordering::AcqRel);
        CRASH_RECORD_GEN.store(0, Ordering::Release);
        if old_fd >= 0 {
            unsafe { libc::close(old_fd) };
        }
    }
}

/// Records a crash from the C ABI (`shorebird_report_crash`) using the
/// lock-free active patch number and pre-opened `pending_crash.bin` fd.
/// Does nothing when crash reporting is not armed.
pub fn report_crash_from_c_api(
    exception_class_id: i32,
    signal: u8,
    frame_count: u8,
    image_kinds: &[u8],
    pc_offsets: &[u64],
) {
    if !is_armed() {
        return;
    }
    let count = usize::from(frame_count)
        .min(MAX_CRASH_FRAMES)
        .min(image_kinds.len())
        .min(pc_offsets.len());
    let mut kinds = [0u8; MAX_CRASH_FRAMES];
    let mut pcs = [0u64; MAX_CRASH_FRAMES];
    if count > 0 {
        kinds[..count].copy_from_slice(&image_kinds[..count]);
        pcs[..count].copy_from_slice(&pc_offsets[..count]);
    }
    let record = CrashRecordV1 {
        patch_number: ACTIVE_PATCH_NUMBER.load(Ordering::Relaxed),
        exception_class_id,
        signal,
        frame_count: count as u8,
        image_kinds: kinds,
        pc_offsets: pcs,
        timestamp: crate::time::unix_timestamp(),
    };
    // Latch only for explicit native signal reports so non-fatal Dart reports
    // (signal == 0) do not blind the process to a later fatal native signal.
    EXPLICIT_CRASH_RECORDED.store(signal != 0, Ordering::Release);
    write_record_to_fd(&record);
}

fn write_record_to_fd(record: &CrashRecordV1) {
    let bytes = record.to_bytes();
    #[cfg(unix)]
    {
        let fd = CRASH_FD.load(Ordering::Acquire);
        if fd >= 0 {
            CRASH_RECORD_GEN.fetch_add(1, Ordering::AcqRel);
            unsafe {
                libc::lseek(fd, 0, libc::SEEK_SET);
                libc::write(fd, bytes.as_ptr().cast(), bytes.len());
            }
            CRASH_RECORD_GEN.fetch_add(1, Ordering::AcqRel);
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(path) = CAPTURE_STATE
            .lock()
            .ok()
            .and_then(|state| state.armed_path.clone())
        {
            let _ = std::fs::write(path, bytes);
        }
    }
}

/// Looks up the engine and release images again, once the engine has loaded
/// the release snapshot, so the signal handler can measure frames in it.
/// Not async-signal-safe.
pub fn refresh_images() {
    #[cfg(unix)]
    if is_armed() {
        crate::crash_stack::refresh_images();
    }
}

/// Installs the chaining signal handlers without an alternate signal stack,
/// for the boot watch (`boot_watch.rs`), which runs in every app with a patch,
/// not only those opted in to crash reporting. It sets no alternate stack: a
/// crash reporter that installs its own only when none is set would otherwise
/// run on ours, which may be smaller than it needs.
#[cfg(unix)]
pub(crate) fn install_signal_handlers() {
    unix_signals::install_handlers();
}

/// Reads and removes `{storage_dir}/pending_crash.bin` if present and valid.
pub fn take_pending_crash(storage_dir: &Path) -> Option<CrashRecordV1> {
    let path = pending_crash_path(storage_dir);
    let bytes = std::fs::read(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    CrashRecordV1::from_bytes(&bytes)
}

#[cfg(unix)]
mod unix_signals {
    use super::*;
    use std::sync::Once;

    static ALT_STACK_ONCE: Once = Once::new();
    static HANDLERS_ONCE: Once = Once::new();
    static mut PREV_SIGSEGV: libc::sigaction = unsafe { std::mem::zeroed() };
    static mut PREV_SIGABRT: libc::sigaction = unsafe { std::mem::zeroed() };
    static mut PREV_SIGBUS: libc::sigaction = unsafe { std::mem::zeroed() };
    static mut PREV_SIGILL: libc::sigaction = unsafe { std::mem::zeroed() };
    static mut PREV_SIGTRAP: libc::sigaction = unsafe { std::mem::zeroed() };

    /// Signals the handler catches only for the boot watch (a Swift
    /// `fatalError`, a Rust or C++ trap); crash reporting doesn't record them.
    fn is_boot_watch_only_signal(sig: libc::c_int) -> bool {
        matches!(sig, libc::SIGILL | libc::SIGTRAP)
    }

    pub fn install() {
        ALT_STACK_ONCE.call_once(|| unsafe {
            // An alternate signal stack is per-thread, so this covers only
            // the thread that first arms. Android's bionic gives every pthread
            // one; elsewhere (iOS, macOS, Linux) a stack overflow on another
            // thread can't run our handler and leaves no record. Left as is:
            // native stack overflows are rare and a miss is never a false
            // record.
            let mut old_ss: libc::stack_t = std::mem::zeroed();
            if libc::sigaltstack(std::ptr::null(), &mut old_ss) == 0
                && (old_ss.ss_flags & libc::SS_DISABLE) != 0
            {
                let stack_size = libc::SIGSTKSZ.max(16384);
                let ss_sp = libc::malloc(stack_size);
                if !ss_sp.is_null() {
                    let ss = libc::stack_t {
                        ss_sp,
                        ss_flags: 0,
                        ss_size: stack_size,
                    };
                    libc::sigaltstack(&ss, std::ptr::null_mut());
                }
            }
        });
        install_handlers();
    }

    pub fn install_handlers() {
        HANDLERS_ONCE.call_once(|| unsafe {
            // Omit SA_RESETHAND so handlers that recover and return (such as
            // ART's implicit null-check SIGSEGV handler on Android) keep the
            // chain intact for subsequent signals instead of leaving SIG_DFL.
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = signal_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);

            // `abort()` ends the process even when SIGABRT is ignored, so
            // ours stays installed to record it.
            libc::sigaction(libc::SIGABRT, &sa, &raw mut PREV_SIGABRT);
            // Where the app ignores a fault signal, leave it ignored: our
            // handler would return from a fault it skips, and the fault would
            // repeat (a hang where the kernel would have ended the process).
            for (sig, prev) in [
                (libc::SIGSEGV, &raw mut PREV_SIGSEGV),
                (libc::SIGBUS, &raw mut PREV_SIGBUS),
                (libc::SIGILL, &raw mut PREV_SIGILL),
                (libc::SIGTRAP, &raw mut PREV_SIGTRAP),
            ] {
                if libc::sigaction(sig, &sa, prev) == 0 && (*prev).sa_sigaction == libc::SIG_IGN {
                    libc::sigaction(sig, prev, std::ptr::null_mut());
                }
            }
        });
    }

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        libc::__error()
    }

    #[cfg(target_os = "android")]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        libc::__errno()
    }

    #[cfg(target_os = "linux")]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        libc::__errno_location()
    }

    pub(super) unsafe fn get_errno() -> libc::c_int {
        *errno_ptr()
    }

    pub(super) unsafe fn set_errno(val: libc::c_int) {
        *errno_ptr() = val;
    }

    struct ErrnoGuard(libc::c_int);

    impl ErrnoGuard {
        unsafe fn save() -> Self {
            Self(get_errno())
        }

        unsafe fn restore(&self) {
            set_errno(self.0);
        }
    }

    impl Drop for ErrnoGuard {
        fn drop(&mut self) {
            unsafe { set_errno(self.0) };
        }
    }

    /// Writes a record of signal `sig` with the crashing thread's stack,
    /// walked from `ucontext` (null records no frames).
    ///
    /// Returns the even seqlock generation of this write when no other write or
    /// truncation overlapped it, so a recovering handler can safely truncate
    /// only its own record.
    pub(super) fn write_signal_record(
        sig: libc::c_int,
        ucontext: *mut libc::c_void,
    ) -> Option<usize> {
        if is_boot_watch_only_signal(sig)
            || !CRASH_CAPTURE_ENABLED.load(Ordering::Acquire)
            || EXPLICIT_CRASH_RECORDED.load(Ordering::Acquire)
        {
            return None;
        }
        let fd = CRASH_FD.load(Ordering::Acquire);
        if fd < 0 {
            return None;
        }
        let raw_time = unsafe { libc::time(std::ptr::null_mut()) };
        let timestamp = if raw_time > 0 { raw_time as u64 } else { 0 };
        let mut image_kinds = [0u8; MAX_CRASH_FRAMES];
        let mut pc_offsets = [0u64; MAX_CRASH_FRAMES];
        let frame_count =
            unsafe { crate::crash_stack::capture(ucontext, &mut image_kinds, &mut pc_offsets) };
        let record = CrashRecordV1 {
            patch_number: ACTIVE_PATCH_NUMBER.load(Ordering::Relaxed),
            exception_class_id: 0,
            signal: sig as u8,
            frame_count,
            image_kinds,
            pc_offsets,
            timestamp,
        };
        let bytes = record.to_bytes();
        let start_gen = CRASH_RECORD_GEN.fetch_add(1, Ordering::AcqRel);
        unsafe {
            libc::lseek(fd, 0, libc::SEEK_SET);
            libc::write(fd, bytes.as_ptr().cast(), bytes.len());
        }
        let end_gen = CRASH_RECORD_GEN
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        (start_gen & 1 == 0 && end_gen == start_gen.wrapping_add(2)).then_some(end_gen)
    }

    /// Truncates `pending_crash.bin` back to zero bytes after a chained handler
    /// recovers, only if `CRASH_RECORD_GEN` still matches `expected_gen` (even).
    pub(super) fn truncate_signal_record(expected_gen: usize) {
        if expected_gen & 1 != 0 || EXPLICIT_CRASH_RECORDED.load(Ordering::Acquire) {
            return;
        }
        if CRASH_RECORD_GEN
            .compare_exchange(
                expected_gen,
                expected_gen.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        let fd = CRASH_FD.load(Ordering::Acquire);
        if fd >= 0 {
            unsafe {
                libc::lseek(fd, 0, libc::SEEK_SET);
                libc::ftruncate(fd, 0);
            }
        }
        CRASH_RECORD_GEN.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) extern "C" fn signal_handler(
        sig: libc::c_int,
        info: *mut libc::siginfo_t,
        ucontext: *mut libc::c_void,
    ) {
        {
            // Restores errno on drop, for the handler we chain to.
            let _errno = unsafe { ErrnoGuard::save() };
            crate::boot_watch::record_fatal_signal(sig);
        }
        let prev = match sig {
            libc::SIGSEGV => &raw const PREV_SIGSEGV,
            libc::SIGABRT => &raw const PREV_SIGABRT,
            libc::SIGBUS => &raw const PREV_SIGBUS,
            libc::SIGILL => &raw const PREV_SIGILL,
            libc::SIGTRAP => &raw const PREV_SIGTRAP,
            _ => std::ptr::null(),
        };
        unsafe { handle_signal(sig, info, ucontext, prev) };
    }

    /// The previous disposition our handler chains to.
    enum PreviousAction {
        SigInfo(extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)),
        Plain(extern "C" fn(libc::c_int)),
        Ignore,
        Default,
    }

    unsafe fn previous_action(prev: *const libc::sigaction) -> PreviousAction {
        if prev.is_null() {
            return PreviousAction::Default;
        }
        let action = *prev;
        let handler = action.sa_sigaction;
        if handler == libc::SIG_IGN {
            return PreviousAction::Ignore;
        }
        if handler == 0 || handler == libc::SIG_DFL {
            return PreviousAction::Default;
        }
        if (action.sa_flags & libc::SA_SIGINFO) != 0 {
            PreviousAction::SigInfo(std::mem::transmute::<
                usize,
                extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void),
            >(handler))
        } else {
            PreviousAction::Plain(std::mem::transmute::<usize, extern "C" fn(libc::c_int)>(
                handler,
            ))
        }
    }

    /// The handler installed for `sig` right now, or `None` if it can't be read.
    unsafe fn current_handler(sig: libc::c_int) -> Option<usize> {
        let mut current: libc::sigaction = std::mem::zeroed();
        (libc::sigaction(sig, std::ptr::null(), &mut current) == 0).then_some(current.sa_sigaction)
    }

    /// Reads the kernel's signal disposition for `sig` directly via raw
    /// `SYS_rt_sigaction`, bypassing interposers such as Android's
    /// `libsigchain`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) unsafe fn kernel_current_handler(sig: libc::c_int) -> Option<usize> {
        // Matches the Linux kernel's `struct kernel_sigaction` layout on
        // x86, x86_64, arm, and aarch64: `sa_handler` at offset 0 and an
        // 8-byte (64-signal) kernel sigset mask.
        #[repr(C)]
        struct KernelSigAction {
            sa_handler: usize,
            _sa_flags: libc::c_ulong,
            _sa_restorer: usize,
            _sa_mask: [u8; 8],
        }
        let mut current: KernelSigAction = std::mem::zeroed();
        let ret = libc::syscall(
            libc::SYS_rt_sigaction,
            sig,
            std::ptr::null::<KernelSigAction>(),
            &raw mut current,
            std::mem::size_of_val(&current._sa_mask),
        );
        (ret == 0).then_some(current.sa_handler)
    }

    /// Non-Linux/Android Unix platforms have no `libsigchain` interposer, so
    /// `current_handler` already reads the kernel disposition directly.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(super) unsafe fn kernel_current_handler(_sig: libc::c_int) -> Option<usize> {
        None
    }

    /// Writes `pending_crash.bin` before chaining to the previous action, then
    /// truncates it back to zero bytes if the chained handler returns without
    /// the process going down.
    ///
    /// Writing before chaining ensures crashes are still recorded when a
    /// chained reporter terminates the process directly (`_exit` or re-raising
    /// after restoring `SIG_DFL`). Truncation on recovery is guarded by
    /// `CRASH_RECORD_GEN` so a recovering handler never erases a concurrent or
    /// nested crash write. `errno` is saved on entry, restored before invoking
    /// a chained handler, and restored again before returning.
    ///
    /// The process is going down when:
    /// - the previous action is the default one, which we run ourselves;
    /// - the previous handler returns from `SIGABRT`: `abort()` then restores
    ///   the default action and raises again, which we never see;
    /// - the previous handler returns having changed the signal's disposition,
    ///   either through `libc::sigaction` or directly in the kernel via
    ///   `SYS_rt_sigaction` past `libsigchain` (as Android's debuggerd handler
    ///   does): crash reporters restore the handler they replaced (usually the
    ///   default) and return or re-raise, so the signal is delivered again
    ///   past us;
    /// - the previous handler returns with the signal pending: it re-raised or
    ///   re-queued it.
    ///
    /// `sig` is blocked with `pthread_sigmask` around chained handler calls so
    /// a previous handler reached through an `SA_NODEFER` wrapper can re-raise
    /// `sig` and return before we check `is_going_down`.
    ///
    /// `SIGABRT` is recorded even when ignored or when a handler returns,
    /// since `abort()` terminates regardless; a `SIGABRT` sent with `kill`
    /// to a handler that returns is the rare false record this accepts.
    pub(super) unsafe fn handle_signal(
        sig: libc::c_int,
        info: *mut libc::siginfo_t,
        ucontext: *mut libc::c_void,
        prev: *const libc::sigaction,
    ) {
        let saved_errno = ErrnoGuard::save();
        match previous_action(prev) {
            PreviousAction::Ignore => {
                if sig == libc::SIGABRT {
                    write_signal_record(sig, ucontext);
                }
            }
            PreviousAction::Default => {
                write_signal_record(sig, ucontext);
                saved_errno.restore();
                run_default_action(sig, prev);
            }
            PreviousAction::SigInfo(f) => {
                chain_to_previous(sig, ucontext, &saved_errno, || f(sig, info, ucontext));
            }
            PreviousAction::Plain(f) => {
                chain_to_previous(sig, ucontext, &saved_errno, || f(sig));
            }
        }
    }

    unsafe fn chain_to_previous(
        sig: libc::c_int,
        ucontext: *mut libc::c_void,
        saved_errno: &ErrnoGuard,
        invoke: impl FnOnce(),
    ) {
        let mut block: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut block);
        libc::sigaddset(&mut block, sig);
        let mut old_mask: libc::sigset_t = std::mem::zeroed();
        let unblock_after = libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut old_mask) == 0
            && libc::sigismember(&old_mask, sig) == 0;

        let before = current_handler(sig);
        let kernel_before = kernel_current_handler(sig);
        let write_gen = write_signal_record(sig, ucontext);

        saved_errno.restore();
        invoke();

        if !is_going_down(sig, before, kernel_before) {
            if let Some(generation) = write_gen {
                truncate_signal_record(generation);
            }
        }

        if unblock_after {
            saved_errno.restore();
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &block, std::ptr::null_mut());
        }
    }

    /// Whether, after a previous handler returned, the process is going down;
    /// see [`handle_signal`].
    unsafe fn is_going_down(
        sig: libc::c_int,
        handler_before: Option<usize>,
        kernel_handler_before: Option<usize>,
    ) -> bool {
        if sig == libc::SIGABRT
            || current_handler(sig) != handler_before
            || kernel_current_handler(sig) != kernel_handler_before
        {
            return true;
        }
        let mut pending: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut pending);
        libc::sigpending(&mut pending) == 0 && libc::sigismember(&pending, sig) == 1
    }

    /// Restores the default action for `sig` and raises it, so the kernel
    /// terminates the process instead of re-entering our handler.
    unsafe fn run_default_action(sig: libc::c_int, prev: *const libc::sigaction) {
        if prev.is_null() {
            let mut dfl: libc::sigaction = std::mem::zeroed();
            dfl.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut dfl.sa_mask);
            libc::sigaction(sig, &dfl, std::ptr::null_mut());
        } else {
            libc::sigaction(sig, prev, std::ptr::null_mut());
        }
        let mut unblock: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut unblock);
        libc::sigaddset(&mut unblock, sig);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &unblock, std::ptr::null_mut());
        libc::raise(sig);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    #[test]
    fn round_trips_sbcr_v1_record_and_dedup_hash() {
        let mut image_kinds = [0u8; MAX_CRASH_FRAMES];
        let mut pc_offsets = [0u64; MAX_CRASH_FRAMES];
        image_kinds[0] = CrashImageKind::Vmcode as u8;
        pc_offsets[0] = 0x4008;
        image_kinds[1] = CrashImageKind::Release as u8;
        pc_offsets[1] = 0x12340;

        let record = CrashRecordV1 {
            patch_number: 3,
            exception_class_id: 42,
            signal: 0,
            frame_count: 2,
            image_kinds,
            pc_offsets,
            timestamp: 1_700_000_000,
        };

        let bytes = record.to_bytes();
        assert_eq!(bytes.len(), 600);
        assert_eq!(bytes.len(), CRASH_RECORD_SIZE);
        let decoded = CrashRecordV1::from_bytes(&bytes).expect("valid SBCR v1");
        assert_eq!(decoded, record);
        assert_eq!(
            decoded.frames(),
            vec![
                CrashFramePayload {
                    image_kind: CrashImageKind::Vmcode,
                    pc_offset: 0x4008,
                },
                CrashFramePayload {
                    image_kind: CrashImageKind::Release,
                    pc_offset: 0x12340,
                },
            ]
        );

        let h1 = decoded.dedup_hash("1.2.3+4");
        let h2 = decoded.dedup_hash("1.2.3+5");
        assert_eq!(h1.len(), 64);
        assert!(h1.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert_ne!(h1, h2);

        let mut other_patch = decoded.clone();
        other_patch.patch_number = 4;
        assert_ne!(h1, other_patch.dedup_hash("1.2.3+4"));

        let mut other_pc = decoded.clone();
        other_pc.pc_offsets[0] = 0x400c;
        assert_ne!(h1, other_pc.dedup_hash("1.2.3+4"));
    }

    #[test]
    fn round_trips_64_frames_and_host_image_kind() {
        let mut image_kinds = [0u8; MAX_CRASH_FRAMES];
        let mut pc_offsets = [0u64; MAX_CRASH_FRAMES];
        for i in 0..MAX_CRASH_FRAMES {
            image_kinds[i] = if i % 4 == 3 {
                CrashImageKind::Host as u8
            } else {
                (i % 3 + 1) as u8
            };
            pc_offsets[i] = 0x1000 + (i as u64) * 4;
        }
        let record = CrashRecordV1 {
            patch_number: 1,
            exception_class_id: 0,
            signal: 11,
            frame_count: MAX_CRASH_FRAMES as u8,
            image_kinds,
            pc_offsets,
            timestamp: 1_700_000_064,
        };
        let bytes = record.to_bytes();
        assert_eq!(bytes.len(), 600);
        let decoded = CrashRecordV1::from_bytes(&bytes).expect("valid 64-frame SBCR v1");
        assert_eq!(decoded, record);
        let frames = decoded.frames();
        assert_eq!(frames.len(), 64);
        assert_eq!(frames[3].image_kind, CrashImageKind::Host);
        assert_eq!(frames[63].image_kind, CrashImageKind::Host);
        assert_eq!(frames[63].pc_offset, 0x1000 + 63 * 4);
        assert_eq!(
            serde_json::to_string(&CrashImageKind::Host).unwrap(),
            "\"host\""
        );
        assert_eq!(
            serde_json::from_str::<CrashImageKind>("\"host\"").unwrap(),
            CrashImageKind::Host
        );
    }

    #[test]
    fn rejects_invalid_sbcr_bytes() {
        assert!(CrashRecordV1::from_bytes(&[0u8; 10]).is_none());
        let mut bad_magic = [0u8; CRASH_RECORD_SIZE];
        bad_magic[0..4].copy_from_slice(b"NOPE");
        bad_magic[4] = 1;
        assert!(CrashRecordV1::from_bytes(&bad_magic).is_none());

        let mut bad_version = [0u8; CRASH_RECORD_SIZE];
        bad_version[0..4].copy_from_slice(b"SBCR");
        bad_version[4] = 2;
        assert!(CrashRecordV1::from_bytes(&bad_version).is_none());
    }

    #[test]
    fn filters_unknown_image_kind_and_out_of_range_pc() {
        let mut image_kinds = [0u8; MAX_CRASH_FRAMES];
        let mut pc_offsets = [0u64; MAX_CRASH_FRAMES];
        image_kinds[0] = 99; // unknown
        pc_offsets[0] = 0x100;
        image_kinds[1] = CrashImageKind::Engine as u8;
        pc_offsets[1] = u64::from(u32::MAX) + 1; // out of 32-bit range
        image_kinds[2] = CrashImageKind::Release as u8;
        pc_offsets[2] = 0x200;

        let record = CrashRecordV1 {
            patch_number: 0,
            exception_class_id: 0,
            signal: 0,
            frame_count: 3,
            image_kinds,
            pc_offsets,
            timestamp: 0,
        };
        assert_eq!(
            record.frames(),
            vec![CrashFramePayload {
                image_kind: CrashImageKind::Release,
                pc_offset: 0x200,
            }]
        );
    }

    #[test]
    #[serial]
    fn report_crash_is_noop_when_disarmed_and_writes_when_armed() {
        reset_for_test();
        let tmp = TempDir::new().unwrap();

        report_crash_from_c_api(17, 0, 1, &[CrashImageKind::Release as u8], &[0x1234]);
        assert!(!pending_crash_path(tmp.path()).exists());

        set_active_patch_number(5);
        arm(tmp.path());
        assert!(is_armed());
        report_crash_from_c_api(17, 0, 1, &[CrashImageKind::Vmcode as u8], &[0x5678]);

        let record = take_pending_crash(tmp.path()).expect("pending crash should exist");
        assert_eq!(record.patch_number, 5);
        assert_eq!(record.exception_class_id, 17);
        assert_eq!(record.frames().len(), 1);
        assert_eq!(record.frames()[0].image_kind, CrashImageKind::Vmcode);
        assert_eq!(record.frames()[0].pc_offset, 0x5678);
        assert!(!pending_crash_path(tmp.path()).exists());

        disarm(tmp.path());
        assert!(!is_armed());
        reset_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn arm_for_same_path_reuses_existing_fd() {
        reset_for_test();
        let tmp = TempDir::new().unwrap();

        arm(tmp.path());
        let first_fd = CRASH_FD.load(Ordering::Acquire);
        assert!(first_fd >= 0);

        arm(tmp.path());
        assert_eq!(CRASH_FD.load(Ordering::Acquire), first_fd);

        reset_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn signal_handler_preserves_explicit_crash_and_chains_without_resethand() {
        use std::sync::atomic::AtomicUsize;

        static PREV_CALLS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn prev_siginfo_handler(
            _sig: libc::c_int,
            _info: *mut libc::siginfo_t,
            _ucontext: *mut libc::c_void,
        ) {
            PREV_CALLS.fetch_add(1, Ordering::SeqCst);
        }

        reset_for_test();
        let tmp = TempDir::new().unwrap();
        set_active_patch_number(7);
        arm(tmp.path());

        // Verify installed handler omits SA_RESETHAND so returning handlers
        // (e.g. ART implicit null checks) keep the chain active.
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::sigaction(libc::SIGSEGV, std::ptr::null(), &mut current) },
            0
        );
        assert_eq!(current.sa_flags & libc::SA_RESETHAND, 0);

        // Chaining to SIG_IGN returns without raising/terminating or recording.
        let mut ign: libc::sigaction = unsafe { std::mem::zeroed() };
        ign.sa_sigaction = libc::SIG_IGN;
        unsafe {
            unix_signals::handle_signal(
                libc::SIGUSR1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ign,
            );
        }
        assert!(take_pending_crash(tmp.path()).is_none());
        arm(tmp.path());

        // A previous handler that recovers (returns, leaving the disposition
        // alone) is invoked every time and leaves no crash record.
        PREV_CALLS.store(0, Ordering::SeqCst);
        let mut prev_sa: libc::sigaction = unsafe { std::mem::zeroed() };
        prev_sa.sa_sigaction = prev_siginfo_handler as *const () as usize;
        prev_sa.sa_flags = libc::SA_SIGINFO;
        unsafe {
            unix_signals::handle_signal(
                libc::SIGSEGV,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &prev_sa,
            );
            unix_signals::handle_signal(
                libc::SIGSEGV,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &prev_sa,
            );
        }
        assert_eq!(PREV_CALLS.load(Ordering::SeqCst), 2);
        assert!(take_pending_crash(tmp.path()).is_none());
        arm(tmp.path());

        // Signal-only crash writes a valid SBCR v1 record with the signal number.
        unix_signals::write_signal_record(libc::SIGSEGV, std::ptr::null_mut());
        let sig_record = take_pending_crash(tmp.path()).expect("signal crash should persist");
        assert_eq!(sig_record.patch_number, 7);
        assert_eq!(sig_record.signal, libc::SIGSEGV as u8);
        assert_eq!(sig_record.frame_count, 0);

        // Re-arm and record an explicit signal crash via C API (signal != 0);
        // a follow-up signal handler invocation must not clobber its frames.
        arm(tmp.path());
        report_crash_from_c_api(
            0,
            libc::SIGABRT as u8,
            1,
            &[CrashImageKind::Vmcode as u8],
            &[0x4008],
        );
        unix_signals::write_signal_record(libc::SIGABRT, std::ptr::null_mut());
        let record = take_pending_crash(tmp.path()).expect("explicit signal crash should persist");
        assert_eq!(record.exception_class_id, 0);
        assert_eq!(record.signal, libc::SIGABRT as u8);
        assert_eq!(record.frames().len(), 1);
        assert_eq!(record.frames()[0].pc_offset, 0x4008);

        reset_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn non_fatal_dart_report_keeps_native_signal_capture_active() {
        reset_for_test();
        let tmp = TempDir::new().unwrap();
        set_active_patch_number(9);
        arm(tmp.path());

        // Non-fatal Dart report (signal == 0) must not latch against later
        // native signals in the same process.
        report_crash_from_c_api(42, 0, 1, &[CrashImageKind::Vmcode as u8], &[0x4008]);
        assert!(!EXPLICIT_CRASH_RECORDED.load(Ordering::Acquire));

        unix_signals::write_signal_record(libc::SIGSEGV, std::ptr::null_mut());
        let record = take_pending_crash(tmp.path()).expect("later SIGSEGV should persist");
        assert_eq!(record.patch_number, 9);
        assert_eq!(record.exception_class_id, 0);
        assert_eq!(record.signal, libc::SIGSEGV as u8);
        assert_eq!(record.frame_count, 0);

        // Repeat with SIGABRT after another non-fatal Dart report.
        arm(tmp.path());
        report_crash_from_c_api(17, 0, 1, &[CrashImageKind::Release as u8], &[0x1234]);
        unix_signals::write_signal_record(libc::SIGABRT, std::ptr::null_mut());
        let record = take_pending_crash(tmp.path()).expect("later SIGABRT should persist");
        assert_eq!(record.patch_number, 9);
        assert_eq!(record.signal, libc::SIGABRT as u8);

        reset_for_test();
    }

    #[test]
    #[serial]
    fn pause_disarms_and_resume_rearms_capture() {
        reset_for_test();
        let tmp = TempDir::new().unwrap();
        set_active_patch_number(3);

        // Pause disarms an armed process and drops crashes until resume.
        arm(tmp.path());
        assert!(is_armed());
        pause();
        assert!(!is_armed());
        report_crash_from_c_api(11, 0, 1, &[CrashImageKind::Release as u8], &[0x100]);
        #[cfg(unix)]
        unix_signals::write_signal_record(libc::SIGSEGV, std::ptr::null_mut());
        assert!(!pending_crash_path(tmp.path()).exists());

        resume();
        assert!(is_armed());
        report_crash_from_c_api(11, 0, 1, &[CrashImageKind::Release as u8], &[0x100]);
        let rec = take_pending_crash(tmp.path()).expect("crash after resume should persist");
        assert_eq!(rec.exception_class_id, 11);

        // arm() called while paused defers arming until resume().
        reset_for_test();
        pause();
        arm(tmp.path());
        assert!(!is_armed());
        resume();
        assert!(is_armed());

        // disarm() while paused clears opt-in so resume() stays disarmed.
        pause();
        disarm(tmp.path());
        resume();
        assert!(!is_armed());

        reset_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn signal_handler_records_only_when_the_process_goes_down() {
        // A crash reporter's handler: puts back the action it replaced and
        // returns, so the signal is delivered again past us. SIGUSR2 starts
        // at the default here, so it puts back SIG_IGN to make a change the
        // test can see without terminating the process.
        extern "C" fn uninstalling_handler(
            sig: libc::c_int,
            _info: *mut libc::siginfo_t,
            _ucontext: *mut libc::c_void,
        ) {
            unsafe {
                let mut ign: libc::sigaction = std::mem::zeroed();
                ign.sa_sigaction = libc::SIG_IGN;
                libc::sigaction(sig, &ign, std::ptr::null_mut());
            }
        }
        extern "C" fn returning_plain_handler(_sig: libc::c_int) {}

        reset_for_test();
        let tmp = TempDir::new().unwrap();
        arm(tmp.path());

        let mut original: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(libc::SIGUSR2, std::ptr::null(), &mut original) };

        let mut uninstalling: libc::sigaction = unsafe { std::mem::zeroed() };
        uninstalling.sa_sigaction = uninstalling_handler as *const () as usize;
        uninstalling.sa_flags = libc::SA_SIGINFO;
        unsafe {
            unix_signals::handle_signal(
                libc::SIGUSR2,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &uninstalling,
            );
            libc::sigaction(libc::SIGUSR2, &original, std::ptr::null_mut());
        }
        let record = take_pending_crash(tmp.path()).expect("disposition change records");
        assert_eq!(record.signal, libc::SIGUSR2 as u8);

        // A handler that re-raises the (blocked) signal and returns, as
        // Android's debuggerd handler does, records.
        extern "C" fn resending_handler(
            sig: libc::c_int,
            _info: *mut libc::siginfo_t,
            _ucontext: *mut libc::c_void,
        ) {
            unsafe { libc::raise(sig) };
        }
        extern "C" fn noop_handler(_sig: libc::c_int) {}
        arm(tmp.path());
        let mut noop: libc::sigaction = unsafe { std::mem::zeroed() };
        noop.sa_sigaction = noop_handler as *const () as usize;
        let mut resending: libc::sigaction = unsafe { std::mem::zeroed() };
        resending.sa_sigaction = resending_handler as *const () as usize;
        resending.sa_flags = libc::SA_SIGINFO;
        unsafe {
            let mut block: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut block);
            libc::sigaddset(&mut block, libc::SIGUSR2);
            let mut old_mask: libc::sigset_t = std::mem::zeroed();
            libc::sigaction(libc::SIGUSR2, &noop, std::ptr::null_mut());
            libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut old_mask);
            unix_signals::handle_signal(
                libc::SIGUSR2,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &resending,
            );
            // Delivers the pending SIGUSR2 to the no-op handler.
            libc::pthread_sigmask(libc::SIG_SETMASK, &old_mask, std::ptr::null_mut());
            libc::sigaction(libc::SIGUSR2, &original, std::ptr::null_mut());
        }
        let record = take_pending_crash(tmp.path()).expect("re-raised signal records");
        assert_eq!(record.signal, libc::SIGUSR2 as u8);

        // SIGABRT from abort() can't be recovered by returning: abort()
        // raises again with the default action, so a return records.
        arm(tmp.path());
        let mut plain: libc::sigaction = unsafe { std::mem::zeroed() };
        plain.sa_sigaction = returning_plain_handler as *const () as usize;
        unsafe {
            unix_signals::handle_signal(
                libc::SIGABRT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &plain,
            );
        }
        let record = take_pending_crash(tmp.path()).expect("returning SIGABRT records");
        assert_eq!(record.signal, libc::SIGABRT as u8);

        // abort() terminates even when SIGABRT is ignored, so SIG_IGN records.
        arm(tmp.path());
        let mut ign: libc::sigaction = unsafe { std::mem::zeroed() };
        ign.sa_sigaction = libc::SIG_IGN;
        unsafe {
            unix_signals::handle_signal(
                libc::SIGABRT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ign,
            );
        }
        let record = take_pending_crash(tmp.path()).expect("ignored SIGABRT records");
        assert_eq!(record.signal, libc::SIGABRT as u8);

        reset_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn handle_signal_blocks_signal_around_previous_handler_when_unblocked() {
        use std::sync::atomic::AtomicUsize;

        static DELIVERED: AtomicUsize = AtomicUsize::new(0);
        static DELIVERED_DURING_PREV: AtomicUsize = AtomicUsize::new(usize::MAX);
        static WAS_BLOCKED_IN_PREV: AtomicBool = AtomicBool::new(false);

        extern "C" fn counting_handler(_sig: libc::c_int) {
            DELIVERED.fetch_add(1, Ordering::SeqCst);
        }
        extern "C" fn resending_prev_handler(
            sig: libc::c_int,
            _info: *mut libc::siginfo_t,
            _ucontext: *mut libc::c_void,
        ) {
            unsafe {
                let mut mask: libc::sigset_t = std::mem::zeroed();
                if libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut mask) == 0 {
                    WAS_BLOCKED_IN_PREV.store(libc::sigismember(&mask, sig) == 1, Ordering::SeqCst);
                }
                libc::raise(sig);
                DELIVERED_DURING_PREV.store(DELIVERED.load(Ordering::SeqCst), Ordering::SeqCst);
            }
        }

        reset_for_test();
        let tmp = TempDir::new().unwrap();
        arm(tmp.path());

        DELIVERED.store(0, Ordering::SeqCst);
        DELIVERED_DURING_PREV.store(usize::MAX, Ordering::SeqCst);
        WAS_BLOCKED_IN_PREV.store(false, Ordering::SeqCst);

        let mut original: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut old_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut sigusr2_set: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut counting: libc::sigaction = unsafe { std::mem::zeroed() };
        counting.sa_sigaction = counting_handler as *const () as usize;
        let mut resending: libc::sigaction = unsafe { std::mem::zeroed() };
        resending.sa_sigaction = resending_prev_handler as *const () as usize;
        resending.sa_flags = libc::SA_SIGINFO;

        let blocked_after = unsafe {
            libc::sigemptyset(&mut sigusr2_set);
            libc::sigaddset(&mut sigusr2_set, libc::SIGUSR2);
            libc::sigaction(libc::SIGUSR2, &counting, &mut original);
            // Simulate entry from an SA_NODEFER wrapper where sig is unblocked.
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &sigusr2_set, &mut old_mask);

            unix_signals::handle_signal(
                libc::SIGUSR2,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &resending,
            );

            let mut after_mask: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut after_mask);
            let blocked_after = libc::sigismember(&after_mask, libc::SIGUSR2) == 1;

            libc::pthread_sigmask(libc::SIG_SETMASK, &old_mask, std::ptr::null_mut());
            libc::sigaction(libc::SIGUSR2, &original, std::ptr::null_mut());
            blocked_after
        };

        assert!(
            WAS_BLOCKED_IN_PREV.load(Ordering::SeqCst),
            "sig must be blocked while previous handler runs"
        );
        assert_eq!(
            DELIVERED_DURING_PREV.load(Ordering::SeqCst),
            0,
            "re-raised signal must stay pending until handle_signal unblocks it"
        );
        assert!(
            !blocked_after,
            "handle_signal must restore unblocked state on return"
        );
        assert_eq!(
            DELIVERED.load(Ordering::SeqCst),
            1,
            "pending re-raised signal must deliver once handle_signal unblocks it"
        );
        let record = take_pending_crash(tmp.path()).expect("re-raised signal should record");
        assert_eq!(record.signal, libc::SIGUSR2 as u8);

        reset_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn kernel_current_handler_matches_platform_disposition() {
        extern "C" fn noop_handler(_sig: libc::c_int) {}

        let mut original: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut noop: libc::sigaction = unsafe { std::mem::zeroed() };
        noop.sa_sigaction = noop_handler as *const () as usize;
        let mut ign: libc::sigaction = unsafe { std::mem::zeroed() };
        ign.sa_sigaction = libc::SIG_IGN;

        let (seen_noop, seen_ign) = unsafe {
            libc::sigaction(libc::SIGUSR2, &noop, &mut original);
            let seen_noop = unix_signals::kernel_current_handler(libc::SIGUSR2);
            libc::sigaction(libc::SIGUSR2, &ign, std::ptr::null_mut());
            let seen_ign = unix_signals::kernel_current_handler(libc::SIGUSR2);
            libc::sigaction(libc::SIGUSR2, &original, std::ptr::null_mut());
            (seen_noop, seen_ign)
        };

        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            assert_eq!(seen_noop, Some(noop_handler as *const () as usize));
            assert_eq!(seen_ign, Some(libc::SIG_IGN));
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            assert_eq!(seen_noop, None);
            assert_eq!(seen_ign, None);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn handle_signal_writes_before_chaining_and_truncates_on_recovery() {
        static SEEN_SIGNAL: AtomicU32 = AtomicU32::new(0);
        static SEEN_PATCH: AtomicU32 = AtomicU32::new(0);
        static PATH_FOR_HANDLER: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

        extern "C" fn inspecting_recovering_handler(
            _sig: libc::c_int,
            _info: *mut libc::siginfo_t,
            _ucontext: *mut libc::c_void,
        ) {
            let path = PATH_FOR_HANDLER.lock().unwrap().clone().unwrap();
            if let Ok(bytes) = std::fs::read(&path) {
                if let Some(rec) = CrashRecordV1::from_bytes(&bytes) {
                    SEEN_SIGNAL.store(u32::from(rec.signal), Ordering::SeqCst);
                    SEEN_PATCH.store(rec.patch_number, Ordering::SeqCst);
                }
            }
        }

        reset_for_test();
        let tmp = TempDir::new().unwrap();
        set_active_patch_number(11);
        arm(tmp.path());

        let path = pending_crash_path(tmp.path());
        *PATH_FOR_HANDLER.lock().unwrap() = Some(path.clone());
        SEEN_SIGNAL.store(0, Ordering::SeqCst);
        SEEN_PATCH.store(0, Ordering::SeqCst);

        let mut prev_sa: libc::sigaction = unsafe { std::mem::zeroed() };
        prev_sa.sa_sigaction = inspecting_recovering_handler as *const () as usize;
        prev_sa.sa_flags = libc::SA_SIGINFO;
        unsafe {
            unix_signals::handle_signal(
                libc::SIGSEGV,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &prev_sa,
            );
        }

        assert_eq!(
            SEEN_SIGNAL.load(Ordering::SeqCst),
            libc::SIGSEGV as u32,
            "pending_crash.bin must be written before chaining"
        );
        assert_eq!(SEEN_PATCH.load(Ordering::SeqCst), 11);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            0,
            "recovering handler must truncate pending_crash.bin to zero bytes"
        );
        assert!(take_pending_crash(tmp.path()).is_none());

        // Subsequent signal write succeeds from offset 0 after truncation.
        arm(tmp.path());
        unix_signals::write_signal_record(libc::SIGBUS, std::ptr::null_mut());
        let rec = take_pending_crash(tmp.path()).expect("subsequent crash should persist");
        assert_eq!(rec.signal, libc::SIGBUS as u8);

        *PATH_FOR_HANDLER.lock().unwrap() = None;
        reset_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn recovery_truncation_skips_when_generation_advances_or_is_odd() {
        extern "C" fn handler_with_concurrent_crash_write(
            _sig: libc::c_int,
            _info: *mut libc::siginfo_t,
            _ucontext: *mut libc::c_void,
        ) {
            report_crash_from_c_api(99, 0, 1, &[CrashImageKind::Vmcode as u8], &[0x2000]);
        }

        reset_for_test();
        let tmp = TempDir::new().unwrap();
        set_active_patch_number(4);
        arm(tmp.path());

        let mut prev_sa: libc::sigaction = unsafe { std::mem::zeroed() };
        prev_sa.sa_sigaction = handler_with_concurrent_crash_write as *const () as usize;
        prev_sa.sa_flags = libc::SA_SIGINFO;
        unsafe {
            unix_signals::handle_signal(
                libc::SIGSEGV,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &prev_sa,
            );
        }

        let rec = take_pending_crash(tmp.path())
            .expect("newer crash written during chained handler must survive recovery truncation");
        assert_eq!(rec.exception_class_id, 99);
        assert_eq!(rec.signal, 0);

        // Stale or odd generations must never truncate a live record.
        arm(tmp.path());
        let generation = unix_signals::write_signal_record(libc::SIGSEGV, std::ptr::null_mut())
            .expect("uncontested write returns even generation");
        assert_eq!(generation & 1, 0);
        unix_signals::truncate_signal_record(generation.wrapping_sub(2));
        unix_signals::truncate_signal_record(generation.wrapping_add(1));
        let rec = take_pending_crash(tmp.path())
            .expect("stale or odd generation must not truncate pending_crash.bin");
        assert_eq!(rec.signal, libc::SIGSEGV as u8);

        reset_for_test();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn handle_signal_preserves_errno_across_handler_and_chained_calls() {
        static SEEN_ERRNO: AtomicI32 = AtomicI32::new(0);

        extern "C" fn clobbering_handler(
            _sig: libc::c_int,
            _info: *mut libc::siginfo_t,
            _ucontext: *mut libc::c_void,
        ) {
            unsafe {
                SEEN_ERRNO.store(unix_signals::get_errno(), Ordering::SeqCst);
                unix_signals::set_errno(libc::EACCES);
            }
        }

        reset_for_test();
        let tmp = TempDir::new().unwrap();
        arm(tmp.path());

        let mut prev_sa: libc::sigaction = unsafe { std::mem::zeroed() };
        prev_sa.sa_sigaction = clobbering_handler as *const () as usize;
        prev_sa.sa_flags = libc::SA_SIGINFO;

        // Recovering chained handler sees original errno and cannot clobber it.
        SEEN_ERRNO.store(0, Ordering::SeqCst);
        let after_recover = unsafe {
            unix_signals::set_errno(libc::ENOSPC);
            unix_signals::handle_signal(
                libc::SIGSEGV,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &prev_sa,
            );
            unix_signals::get_errno()
        };
        assert_eq!(
            SEEN_ERRNO.load(Ordering::SeqCst),
            libc::ENOSPC,
            "chained handler must observe original errno"
        );
        assert_eq!(
            after_recover,
            libc::ENOSPC,
            "handle_signal must restore errno on return"
        );

        // Going-down chained handler (SIGABRT) also preserves errno.
        SEEN_ERRNO.store(0, Ordering::SeqCst);
        let after_abort = unsafe {
            unix_signals::set_errno(libc::EPERM);
            unix_signals::handle_signal(
                libc::SIGABRT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &prev_sa,
            );
            unix_signals::get_errno()
        };
        assert_eq!(SEEN_ERRNO.load(Ordering::SeqCst), libc::EPERM);
        assert_eq!(after_abort, libc::EPERM);

        // Ignored SIGABRT path also preserves errno.
        let mut ign: libc::sigaction = unsafe { std::mem::zeroed() };
        ign.sa_sigaction = libc::SIG_IGN;
        let after_ign = unsafe {
            unix_signals::set_errno(libc::EROFS);
            unix_signals::handle_signal(
                libc::SIGABRT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ign,
            );
            unix_signals::get_errno()
        };
        assert_eq!(after_ign, libc::EROFS);

        reset_for_test();
    }
}
