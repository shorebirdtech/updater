// cspell:words AAPCS cflags cmdsize cpusubtype cputype dladdr dli dlpi dyld
// cspell:words EFAULT fbase fomit getpid gprs gregs inproc iovec libsystem
// cspell:words libunwindstack mbranch mcontext mcsize memsz mprotect ncmds
// cspell:words nomem nostack phdr phnum readv regs seccomp segname
// cspell:words sizeofcmds syscall sysconf vaddr vmaddr vmsize xpaclri
// cspell:words blraa blraaz blrab blrabz BLRA adrp insn sigreturn vtable
//! Async-signal-safe capture of the crashing thread's stack, for the crash
//! signal handler in `crash_reporting`.
//!
//! The handler walks the frame-pointer chain from the registers the kernel
//! saved in the signal's `ucontext`, as sentry-native's `inproc` backend and
//! PLCrashReporter do, and keeps each frame that falls in the Flutter engine,
//! the release's AOT snapshot or a patch as an offset within that image.
//!
//! Offsets match what `Dart_GetStackTracePcOffsets` reports for an unhandled
//! Dart exception, so both kinds of crash symbolicate against the same index:
//! - an ELF snapshot (`libapp.so`, a patch's `dlc.vmcode`) is measured from
//!   its load bias, and a Mach-O one (`App.framework`, which flutter_tools
//!   builds with `--snapshot_kind=app-aot-macho-dylib`) from its header,
//!   where `__TEXT`'s `vmaddr` lands. Either way that is the instructions'
//!   relocated address plus their offset, what `TryResolveRelocatedPcOffset`
//!   in the VM's `dart_api_impl.cc` reports for a shared-object snapshot;
//! - every frame but the interrupted one is a call address (return address
//!   minus one), so a call that ends a function names that function.
//!
//! Nothing here allocates, locks or calls into the dynamic loader while a
//! signal is being handled. Image ranges are looked up beforehand by
//! [`refresh_images`] and kept in atomics; every stack read goes through a
//! system call that reports an unreadable address as an error instead of
//! faulting (`process_vm_readv` on Linux and Android, `vm_read_overwrite` on
//! Apple), so a corrupt frame pointer ends the walk rather than raising a
//! second fault inside our handler, which would kill the process before the
//! previous handler (the platform's or another crash reporter's) ran.
//!
//! Limits, by platform:
//! - Android's engine is built with `-fomit-frame-pointer` (the Flutter
//!   buildroot's `common_optimize_on_cflags`), so a walk that enters engine
//!   code may stop there or skip frames. There `x29` is an ordinary register,
//!   and when it happens to hold a stack address the two words it points at
//!   look like a frame record. On arm64 a return address is kept only when
//!   the instruction before it is a call (`BL`, `BLR`, `BLRA*`, or Dart's FFI
//!   exit frame `ADR <Xd>, #4`), so a "record" whose second word is a code
//!   pointer of another kind (a function or vtable entry, an address inside a
//!   function) ends the walk instead of adding a frame. A real return address
//!   left in a dead stack slot by an earlier call still passes, so a walk
//!   through engine code can still add a frame that isn't on the stack now. Dart AOT code always keeps frame
//!   pointers, and Apple's arm64 ABI requires them, so Dart frames and iOS
//!   engine frames walk.
//! - The check assumes code is readable. Code mapped execute-only would end
//!   every walk at its first frame. On Linux and Android a crash inside
//!   another signal handler ends at the kernel's `__kernel_rt_sigreturn`,
//!   which follows a `nop`, not a call.
//! - On x86_64 (Linux desktop, Android emulators) calls have several lengths,
//!   so return addresses aren't checked that way.
//! - Linux desktop and x64 macOS engines load the snapshot with Dart's own ELF
//!   loader rather than the platform's, so the walk finds no Dart frames there,
//!   only engine ones.
//! - 32-bit targets (armv7, x86) record only the interrupted instruction:
//!   neither ABI keeps a frame-pointer chain we can rely on.
//! - On arm64 the caller of a leaf function is in `lr`, not in a frame
//!   record, so that one frame is missed. `lr` isn't used: outside a leaf it
//!   holds a stale address in the crashing function, a frame that isn't there.

use crate::crash_reporting::{CrashImageKind, MAX_CRASH_FRAMES};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The most frames walked before giving up, so a looping chain the checks
/// below miss still ends.
const MAX_WALK_DEPTH: usize = 256;

/// How far above the interrupted stack pointer a frame pointer may be. A
/// thread's stack is at most a few MiB (8 MiB for a main thread on Linux), so
/// anything past this is not a frame on it: most often a heap pointer in a
/// register code built without frame pointers uses for something else.
const MAX_STACK_SPAN: usize = 16 * 1024 * 1024;

/// One image's executable range and the base its offsets are measured from.
/// `start == 0` means the image isn't known.
struct ImageRange {
    start: AtomicUsize,
    end: AtomicUsize,
    base: AtomicUsize,
}

/// An image's `(start, end, base)`: frames in `start..end` are measured from
/// `base`, with `base <= start`.
type Range = (usize, usize, usize);

impl ImageRange {
    const fn new() -> Self {
        Self {
            start: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
            base: AtomicUsize::new(0),
        }
    }

    /// Publishes a range. `start` is cleared first and written last so a
    /// signal handler reading mid-update sees no image rather than a mix.
    fn set(&self, range: Option<Range>) {
        self.start.store(0, Ordering::Release);
        if let Some((start, end, base)) = range {
            if base > start {
                return;
            }
            self.end.store(end, Ordering::Release);
            self.base.store(base, Ordering::Release);
            self.start.store(start, Ordering::Release);
        }
    }

    /// The offset of `pc` from this image's base, if `pc` is in its range.
    fn offset_of(&self, pc: usize) -> Option<u64> {
        let start = self.start.load(Ordering::Acquire);
        if start == 0 || pc < start || pc >= self.end.load(Ordering::Acquire) {
            return None;
        }
        let base = self.base.load(Ordering::Acquire);
        pc.checked_sub(base).map(|offset| offset as u64)
    }
}

static ENGINE: ImageRange = ImageRange::new();
static RELEASE: ImageRange = ImageRange::new();
static PATCH: ImageRange = ImageRange::new();
static HOST: ImageRange = ImageRange::new();

/// Looks up where the engine (the image holding this code), the release
/// snapshot, a loaded patch, and the host app binary are mapped, for
/// [`capture`] to read during a crash.
///
/// Not async-signal-safe: it asks the dynamic loader. Called when crash
/// capture is armed and again at launch start, by which point the engine has
/// loaded the snapshot it boots.
pub fn refresh_images() {
    let images = platform::find_images(refresh_images as *const () as usize);
    ENGINE.set(images.engine);
    RELEASE.set(images.release);
    PATCH.set(images.patch);
    HOST.set(images.host);
}

/// Clears the image table between tests.
#[cfg(test)]
pub fn reset_images_for_test() {
    ENGINE.set(None);
    RELEASE.set(None);
    PATCH.set(None);
    HOST.set(None);
}

/// Classifies `pc` as an engine, release, patch, or host frame.
fn classify(pc: usize) -> Option<(CrashImageKind, u64)> {
    [
        (&ENGINE, CrashImageKind::Engine),
        (&RELEASE, CrashImageKind::Release),
        (&PATCH, CrashImageKind::Vmcode),
        (&HOST, CrashImageKind::Host),
    ]
    .into_iter()
    .find_map(|(image, kind)| image.offset_of(pc).map(|offset| (kind, offset)))
}

/// Ranges found by `find_images`.
#[derive(Debug, Default)]
struct Images {
    engine: Option<Range>,
    release: Option<Range>,
    patch: Option<Range>,
    host: Option<Range>,
}

/// Captures the frames of the thread `ucontext` was saved from into
/// `image_kinds` and `pc_offsets`, innermost first, keeping only frames in an
/// image the server symbolicates. Returns how many it kept.
///
/// # Safety
/// `ucontext` is null or the third argument the kernel passed an
/// `SA_SIGINFO` handler. Async-signal-safe.
pub unsafe fn capture(
    ucontext: *mut libc::c_void,
    image_kinds: &mut [u8; MAX_CRASH_FRAMES],
    pc_offsets: &mut [u64; MAX_CRASH_FRAMES],
) -> u8 {
    match platform::registers(ucontext) {
        Some(regs) => capture_from(regs, PROCESS_MEMORY, image_kinds, pc_offsets),
        None => 0,
    }
}

/// How a walk reads the stack and code it passes through. Both reads return
/// `None` for an address they can't read, never fault.
#[derive(Clone, Copy)]
struct Memory {
    /// The frame record at a frame pointer: the caller's frame pointer, then
    /// the return address.
    read_record: unsafe fn(usize) -> Option<(usize, usize)>,
    /// The 32-bit instruction word at an address.
    read_instruction: unsafe fn(usize) -> Option<u32>,
}

/// This process's memory, read through [`platform::read`].
const PROCESS_MEMORY: Memory = Memory {
    read_record: read_frame_record,
    read_instruction,
};

unsafe fn read_frame_record(fp: usize) -> Option<(usize, usize)> {
    let mut record = [0usize; 2];
    platform::read(
        fp,
        record.as_mut_ptr().cast(),
        std::mem::size_of_val(&record),
    )
    .then_some((record[0], record[1]))
}

unsafe fn read_instruction(address: usize) -> Option<u32> {
    let mut word = 0u32;
    platform::read(address, (&raw mut word).cast(), std::mem::size_of::<u32>()).then_some(word)
}

/// Whether `insn` is an arm64 call that leaves its return address in `x30`
/// (`BL`, `BLR`, or a pointer-authenticating `BLRAA`/`BLRAB` and their `Z`
/// forms), or `ADR <Xd>, #4`, which Dart's arm64 FFI exit frame uses to
/// compute the saved return address of the instruction right after it.
fn is_arm64_call(insn: u32) -> bool {
    insn & 0xfc00_0000 == 0x9400_0000 // BL <label>
        || insn & 0xffff_fc1f == 0xd63f_0000 // BLR <Xn>
        || insn & 0xffff_f81f == 0xd63f_081f // BLRAAZ, BLRABZ <Xn>
        || insn & 0xffff_f800 == 0xd73f_0800 // BLRAA, BLRAB <Xn>, <Xm|SP>
        || insn & 0xffff_ffe0 == 0x1000_0020 // ADR <Xd>, #4 (Dart FFI exit frame)
}

/// Whether `ret` follows a call, so it could have been pushed by one. Only
/// checked on arm64, where every instruction is four bytes.
fn follows_call(ret: usize, memory: Memory) -> bool {
    if !cfg!(target_arch = "aarch64") {
        return true;
    }
    ret >= 4
        && ret.is_multiple_of(4)
        && unsafe { (memory.read_instruction)(ret - 4) }.is_some_and(is_arm64_call)
}

/// [`capture`] from already-read registers, reading through `memory`.
fn capture_from(
    regs: Registers,
    memory: Memory,
    image_kinds: &mut [u8; MAX_CRASH_FRAMES],
    pc_offsets: &mut [u64; MAX_CRASH_FRAMES],
) -> u8 {
    let mut count = 0usize;
    walk(regs, memory, |pc| {
        if let Some((kind, offset)) = classify(pc) {
            image_kinds[count] = kind as u8;
            pc_offsets[count] = offset;
            count += 1;
        }
        count < MAX_CRASH_FRAMES
    });
    count as u8
}

/// The registers a walk starts from: the interrupted instruction, the stack
/// pointer and, on targets that keep a frame-pointer chain, the frame pointer.
#[derive(Clone, Copy, Debug)]
struct Registers {
    pc: usize,
    sp: usize,
    fp: Option<usize>,
}

/// Walks the frame-pointer chain from `regs`, passing the interrupted program
/// counter and then each caller's call address (its return address minus
/// one) to `visit` until it returns false or the chain ends.
///
/// A frame record is two words at the frame pointer: the caller's frame
/// pointer, then the return address. That holds for arm64 (AAPCS64 and
/// Apple's ABI), x86_64 (`push rbp; mov rbp, rsp`) and Dart's own frames on
/// both. Every frame pointer must be word-aligned, above the last one and
/// within [`MAX_STACK_SPAN`] of the interrupted stack pointer, and on arm64
/// every return address must follow a call; anything else ends the walk.
fn walk(regs: Registers, memory: Memory, mut visit: impl FnMut(usize) -> bool) {
    if regs.pc != 0 && !visit(regs.pc) {
        return;
    }
    let Some(mut fp) = regs.fp else {
        return;
    };
    let on_stack = |fp: usize| {
        fp >= regs.sp
            && fp - regs.sp < MAX_STACK_SPAN
            && fp.is_multiple_of(std::mem::size_of::<usize>())
    };
    for _ in 0..MAX_WALK_DEPTH {
        if !on_stack(fp) {
            return;
        }
        let Some((next_fp, ret)) = (unsafe { (memory.read_record)(fp) }) else {
            return;
        };
        let ret = strip_pointer_auth(ret);
        if ret <= 1 || !follows_call(ret, memory) || !visit(ret - 1) {
            return;
        }
        if next_fp <= fp {
            return;
        }
        fp = next_fp;
    }
}

/// Strips a pointer-authentication signature from a saved return address
/// with `xpaclri`, which knows the process's virtual address size (39 bits on
/// most Android kernels, so no fixed mask fits). Encoded as `hint #7`, a no-op
/// on cores without pointer authentication. Return addresses saved by
/// libraries built with `-mbranch-protection` (bionic, Apple's arm64e system
/// libraries) are signed; without this, the engine frame above a call into
/// libc would fall outside every image.
#[cfg(target_arch = "aarch64")]
fn strip_pointer_auth(addr: usize) -> usize {
    let mut addr = addr;
    unsafe {
        std::arch::asm!(
            "hint #7",
            inout("x30") addr,
            options(nomem, nostack, preserves_flags),
        );
    }
    addr
}

#[cfg(not(target_arch = "aarch64"))]
fn strip_pointer_auth(addr: usize) -> usize {
    addr
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod platform {
    use super::{Images, Registers};
    use std::ffi::CStr;

    /// Copies `size` bytes at `address` into `out` with `process_vm_readv` on
    /// our own process, which returns `EFAULT` for an unmapped address instead
    /// of faulting. libunwindstack reads local memory the same way inside app
    /// processes, so app seccomp policies allow it. Made as a raw system call:
    /// bionic only has the wrapper from API 23, and 32-bit engines target 21.
    pub unsafe fn read(address: usize, out: *mut u8, size: usize) -> bool {
        let local = libc::iovec {
            iov_base: out.cast(),
            iov_len: size,
        };
        let remote = libc::iovec {
            iov_base: address as *mut libc::c_void,
            iov_len: size,
        };
        let read = libc::syscall(
            libc::SYS_process_vm_readv,
            libc::getpid(),
            &local as *const libc::iovec,
            1 as libc::c_ulong,
            &remote as *const libc::iovec,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
        );
        read == size as libc::c_long
    }

    pub unsafe fn registers(ucontext: *mut libc::c_void) -> Option<Registers> {
        if ucontext.is_null() {
            return None;
        }
        let uc = &*(ucontext as *const libc::ucontext_t);
        #[cfg(target_arch = "aarch64")]
        {
            Some(Registers {
                pc: uc.uc_mcontext.pc as usize,
                sp: uc.uc_mcontext.sp as usize,
                fp: Some(uc.uc_mcontext.regs[29] as usize),
            })
        }
        #[cfg(target_arch = "x86_64")]
        {
            Some(Registers {
                pc: uc.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
                sp: uc.uc_mcontext.gregs[libc::REG_RSP as usize] as usize,
                fp: Some(uc.uc_mcontext.gregs[libc::REG_RBP as usize] as usize),
            })
        }
        #[cfg(all(target_arch = "arm", target_os = "android"))]
        {
            Some(Registers {
                pc: uc.uc_mcontext.arm_pc as usize,
                sp: uc.uc_mcontext.arm_sp as usize,
                fp: None,
            })
        }
        #[cfg(all(target_arch = "x86", target_os = "android"))]
        {
            Some(Registers {
                pc: uc.uc_mcontext.gregs[libc::REG_EIP as usize] as usize,
                sp: uc.uc_mcontext.gregs[libc::REG_ESP as usize] as usize,
                fp: None,
            })
        }
        #[cfg(not(any(
            target_arch = "aarch64",
            target_arch = "x86_64",
            all(target_arch = "arm", target_os = "android"),
            all(target_arch = "x86", target_os = "android"),
        )))]
        {
            let _ = uc;
            None
        }
    }

    /// `PF_X` from `elf.h`: the segment is executable. Not in libc for Android.
    const PF_X: u32 = 1;

    struct Search {
        own_address: usize,
        images: Images,
    }

    /// Finds the engine (the object holding `own_address`), the release
    /// (`libapp.so`, Flutter's default AOT library name) and a booted patch
    /// (`dlc.vmcode`, which the engine loads in the release's place) among
    /// loaded objects. Each range spans the object's executable `PT_LOAD`
    /// segments; offsets are measured from the load bias, which is what the
    /// ELF symbol values in a symbol index are relative to.
    pub fn find_images(own_address: usize) -> Images {
        let mut search = Search {
            own_address,
            images: Images::default(),
        };
        unsafe {
            libc::dl_iterate_phdr(Some(visit), (&raw mut search).cast());
        }
        search.images
    }

    /// Whether `name` is an Android app-bundled native library (not the
    /// engine, Dart AOT snapshot, or NDK C++ runtime).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn is_android_host_so(name: &[u8]) -> bool {
        name.starts_with(b"/data/app/")
            && name.ends_with(b".so")
            && !name.ends_with(b"/libc++_shared.so")
            && !name.ends_with(b"/libflutter.so")
            && !name.ends_with(b"/libapp.so")
    }

    fn is_host_image(name: &[u8]) -> bool {
        #[cfg(target_os = "android")]
        {
            is_android_host_so(name)
        }
        #[cfg(not(target_os = "android"))]
        {
            name.is_empty()
        }
    }

    unsafe extern "C" fn visit(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut libc::c_void,
    ) -> libc::c_int {
        let search = &mut *(data as *mut Search);
        let info = &*info;
        if info.dlpi_phdr.is_null() {
            return 0;
        }
        let bias = info.dlpi_addr as usize;
        let headers = std::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum));
        let mut start = usize::MAX;
        let mut end = 0usize;
        for header in headers {
            if header.p_type == libc::PT_LOAD && (header.p_flags & PF_X) != 0 {
                let seg_start = bias.wrapping_add(header.p_vaddr as usize);
                start = start.min(seg_start);
                end = end.max(seg_start.wrapping_add(header.p_memsz as usize));
            }
        }
        if start >= end || start == 0 {
            return 0;
        }
        let range = Some((start, end, bias));
        if (start..end).contains(&search.own_address) {
            search.images.engine = range;
        } else if !info.dlpi_name.is_null() {
            let name = CStr::from_ptr(info.dlpi_name).to_bytes();
            // Older bionic reports a library by its bare name.
            if name == b"libapp.so" || name.ends_with(b"/libapp.so") {
                search.images.release = range;
            } else if name.ends_with(b"/dlc.vmcode") {
                search.images.patch = range;
            } else if search.images.host.is_none() && is_host_image(name) {
                search.images.host = range;
            }
        }
        0
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn recognizes_android_host_so_paths() {
            assert!(super::is_android_host_so(
                b"/data/app/~~abc==/com.example.app-xyz==/lib/arm64/lib_native.so"
            ));
            assert!(super::is_android_host_so(
                b"/data/app/~~abc==/com.example.app-xyz==/base.apk!/lib/arm64-v8a/lib_host.so"
            ));
            assert!(!super::is_android_host_so(
                b"/data/app/~~abc==/com.example.app-xyz==/lib/arm64/libapp.so"
            ));
            assert!(!super::is_android_host_so(
                b"/data/app/~~abc==/com.example.app-xyz==/lib/arm64/libflutter.so"
            ));
            assert!(!super::is_android_host_so(
                b"/data/app/~~abc==/com.example.app-xyz==/lib/arm64/libc++_shared.so"
            ));
            assert!(!super::is_android_host_so(b"/system/lib64/libc.so"));
        }
    }
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
mod platform {
    use super::{Images, Range, Registers};
    use std::ffi::CStr;

    // libc deprecates its Mach-O and Mach declarations in favor of the `mach2`
    // crate; the few used here are declared directly rather than adding a
    // dependency to every app.
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const MH_EXECUTE: u32 = 0x2;
    const LC_SEGMENT_64: u32 = 0x19;

    /// `struct mach_header_64` (`mach-o/loader.h`).
    #[repr(C)]
    struct MachHeader64 {
        magic: u32,
        cputype: i32,
        cpusubtype: i32,
        filetype: u32,
        ncmds: u32,
        sizeofcmds: u32,
        flags: u32,
        reserved: u32,
    }

    /// `struct load_command`.
    #[repr(C)]
    struct LoadCommand {
        cmd: u32,
        cmdsize: u32,
    }

    /// `struct segment_command_64` up to `vmsize`.
    #[repr(C)]
    struct SegmentCommand64 {
        cmd: u32,
        cmdsize: u32,
        segname: [u8; 16],
        vmaddr: u64,
        vmsize: u64,
    }

    extern "C" {
        static mach_task_self_: libc::mach_port_t;
        fn _dyld_image_count() -> u32;
        fn _dyld_get_image_header(image_index: u32) -> *const MachHeader64;
        fn _dyld_get_image_name(image_index: u32) -> *const libc::c_char;

        /// Copies `size` bytes at `address` in `target_task` into `data`,
        /// returning an error for an unreadable address instead of faulting.
        /// PLCrashReporter and KSCrash read the crashed thread's stack with it.
        fn vm_read_overwrite(
            target_task: libc::mach_port_t,
            address: usize,
            size: usize,
            data: usize,
            outsize: *mut usize,
        ) -> libc::c_int;
    }

    /// Copies `size` bytes at `address` into `out`, or returns false.
    pub unsafe fn read(address: usize, out: *mut u8, size: usize) -> bool {
        let mut read = 0usize;
        let result = vm_read_overwrite(mach_task_self_, address, size, out as usize, &mut read);
        result == 0 && read == size
    }

    /// The start of Darwin's `ucontext_t` (`sys/_types/_ucontext.h`), up to the
    /// machine context pointer, which libc doesn't define.
    #[repr(C)]
    struct DarwinUcontext {
        uc_onstack: libc::c_int,
        uc_sigmask: u32,
        uc_stack: libc::stack_t,
        uc_link: *mut libc::c_void,
        uc_mcsize: usize,
        uc_mcontext: *const MachineContext,
    }

    /// `__darwin_mcontext64` up to the program counter: `__es`
    /// (`__darwin_arm_exception_state64`, 16 bytes) then `__ss`
    /// (`__darwin_arm_thread_state64`).
    #[cfg(target_arch = "aarch64")]
    #[repr(C)]
    struct MachineContext {
        exception_state: [u64; 2],
        x: [u64; 29],
        fp: u64,
        lr: u64,
        sp: u64,
        pc: u64,
    }

    /// `__darwin_mcontext64` up to `rip`: `__es`
    /// (`__darwin_x86_exception_state64`, 16 bytes) then `__ss`
    /// (`__darwin_x86_thread_state64`: rax, rbx, rcx, rdx, rdi, rsi, rbp,
    /// rsp, r8-r15, rip).
    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    struct MachineContext {
        exception_state: [u64; 2],
        gprs: [u64; 16],
        rip: u64,
    }

    pub unsafe fn registers(ucontext: *mut libc::c_void) -> Option<Registers> {
        if ucontext.is_null() {
            return None;
        }
        let uc = &*(ucontext as *const DarwinUcontext);
        if uc.uc_mcontext.is_null() {
            return None;
        }
        let mc = &*uc.uc_mcontext;
        #[cfg(target_arch = "aarch64")]
        {
            Some(Registers {
                pc: mc.pc as usize,
                sp: mc.sp as usize,
                fp: Some(mc.fp as usize),
            })
        }
        #[cfg(target_arch = "x86_64")]
        {
            Some(Registers {
                pc: mc.rip as usize,
                sp: mc.gprs[7] as usize,
                fp: Some(mc.gprs[6] as usize),
            })
        }
    }

    /// The `__TEXT` segment of the image whose header is at `header`:
    /// `(start, end, base)`, all slid, with `base` the header itself, which is
    /// where `__TEXT`'s `vmaddr` lands.
    unsafe fn text_range(header: *const MachHeader64) -> Option<Range> {
        if header.is_null() || (*header).magic != MH_MAGIC_64 {
            return None;
        }
        let mut command = header.add(1) as *const u8;
        for _ in 0..(*header).ncmds {
            let load = &*(command as *const LoadCommand);
            if load.cmd == LC_SEGMENT_64 {
                let segment = &*(command as *const SegmentCommand64);
                if segment.segname.starts_with(b"__TEXT\0") {
                    let start = header as usize;
                    return Some((start, start + segment.vmsize as usize, start));
                }
            }
            command = command.add(load.cmdsize as usize);
        }
        None
    }

    /// Whether `name` is a Flutter app's `App.framework` binary, as iOS
    /// (`App.framework/App`) and macOS (`App.framework/Versions/A/App`) lay it
    /// out.
    fn is_release(name: &[u8]) -> bool {
        name.ends_with(b"/App") && name.windows(15).any(|w| w == b"/App.framework/")
    }

    /// Finds the engine (the image holding `own_address`), the host executable
    /// (`MH_EXECUTE`, e.g. `Runner`), and the release (`App.framework`) among
    /// the images dyld has loaded, each measured from its header. An arm64
    /// patch is interpreted, so it has no native frames to find.
    pub fn find_images(own_address: usize) -> Images {
        let mut images = Images::default();
        unsafe {
            for index in 0.._dyld_image_count() {
                let header = _dyld_get_image_header(index);
                let Some(range) = text_range(header) else {
                    continue;
                };
                if (range.0..range.1).contains(&own_address) {
                    images.engine = Some(range);
                    continue;
                }
                if (*header).filetype == MH_EXECUTE {
                    images.host = Some(range);
                    continue;
                }
                let name = _dyld_get_image_name(index);
                if !name.is_null() && is_release(CStr::from_ptr(name).to_bytes()) {
                    images.release = Some(range);
                }
            }
        }
        images
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn recognizes_app_framework_paths() {
            assert!(super::is_release(b"/private/var/containers/Bundle/Application/X/Runner.app/Frameworks/App.framework/App"));
            assert!(super::is_release(
                b"/Applications/Runner.app/Contents/Frameworks/App.framework/Versions/A/App"
            ));
            assert!(!super::is_release(
                b"/Runner.app/Frameworks/Flutter.framework/Flutter"
            ));
            assert!(!super::is_release(
                b"/Runner.app/Frameworks/MyApp.framework/App"
            ));
        }

        #[test]
        fn finds_host_executable_when_own_address_is_in_another_image() {
            let images = super::find_images(0);
            assert!(images.engine.is_none());
            let (start, end, base) = images.host.expect("MH_EXECUTE image should be found");
            assert_eq!(base, start);
            assert!(end > start);
            let fn_addr =
                finds_host_executable_when_own_address_is_in_another_image as *const () as usize;
            assert!((start..end).contains(&fn_addr));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    /// Reads frame records from plain memory the test owns.
    unsafe fn read_test_record(fp: usize) -> Option<(usize, usize)> {
        let record = fp as *const usize;
        Some((*record, *record.add(1)))
    }

    /// Every fake return address follows a `BL`.
    unsafe fn read_test_call(_address: usize) -> Option<u32> {
        Some(0x9400_0000)
    }

    const TEST_MEMORY: Memory = Memory {
        read_record: read_test_record,
        read_instruction: read_test_call,
    };

    fn collect(regs: Registers, memory: Memory) -> Vec<usize> {
        let mut pcs = Vec::new();
        walk(regs, memory, |pc| {
            pcs.push(pc);
            true
        });
        pcs
    }

    const WORD: usize = std::mem::size_of::<usize>();

    /// Lays out a fake stack of frame records, each `[caller fp, return
    /// address]`, at increasing addresses, ending in a null frame pointer.
    fn fake_stack(returns: &[usize]) -> Vec<usize> {
        let mut stack = vec![0usize; returns.len() * 4];
        let base = stack.as_ptr() as usize;
        for (i, ret) in returns.iter().enumerate() {
            let next = if i + 1 < returns.len() {
                base + (i + 1) * 4 * WORD
            } else {
                0
            };
            stack[i * 4] = next;
            stack[i * 4 + 1] = *ret;
        }
        stack
    }

    /// Registers interrupted at `pc` with `stack`'s first record as the frame
    /// pointer and the stack pointer just below it.
    fn regs_on(stack: &[usize], pc: usize) -> Registers {
        let fp = stack.as_ptr() as usize;
        Registers {
            pc,
            sp: fp - 4 * WORD,
            fp: Some(fp),
        }
    }

    #[test]
    fn walks_the_frame_pointer_chain_as_call_addresses() {
        let stack = fake_stack(&[0x1004, 0x2008, 0x300c]);
        // The interrupted pc is kept as is; each return address becomes the
        // call before it.
        assert_eq!(
            collect(regs_on(&stack, 0x1000), TEST_MEMORY),
            vec![0x1000, 0x1003, 0x2007, 0x300b]
        );
    }

    #[test]
    fn walks_callers_when_interrupted_pc_is_null() {
        let stack = fake_stack(&[0x1004, 0x2008]);
        assert_eq!(
            collect(regs_on(&stack, 0), TEST_MEMORY),
            vec![0x1003, 0x2007]
        );
    }

    #[test]
    fn stops_on_a_chain_that_does_not_climb_the_stack() {
        let mut stack = fake_stack(&[0x1004, 0x2008, 0x300c]);
        // The second record points back at the first: a loop.
        stack[4] = stack.as_ptr() as usize;
        assert_eq!(
            collect(regs_on(&stack, 0x1000), TEST_MEMORY),
            vec![0x1000, 0x1003, 0x2007]
        );
    }

    #[test]
    fn stops_on_a_frame_pointer_off_the_stack() {
        let stack = fake_stack(&[0x1004]);
        let mut misaligned = regs_on(&stack, 0x1000);
        misaligned.fp = Some(stack.as_ptr() as usize + 1);
        assert_eq!(collect(misaligned, TEST_MEMORY), vec![0x1000]);

        // Below the stack pointer: x29 or rbp used as a general register.
        let mut below = regs_on(&stack, 0x1000);
        below.sp = stack.as_ptr() as usize + WORD;
        assert_eq!(collect(below, TEST_MEMORY), vec![0x1000]);

        // A caller frame pointer far above the stack pointer is never read.
        let mut far = fake_stack(&[0x1004, 0x2008]);
        far[0] = far.as_ptr() as usize + MAX_STACK_SPAN + 64;
        assert_eq!(
            collect(regs_on(&far, 0x1000), TEST_MEMORY),
            vec![0x1000, 0x1003]
        );
    }

    #[test]
    fn records_only_the_pc_without_a_frame_pointer() {
        let regs = Registers {
            pc: 0x1000,
            sp: 0,
            fp: None,
        };
        assert_eq!(collect(regs, TEST_MEMORY), vec![0x1000]);
    }

    /// Maps two pages, the second inaccessible, and returns the address of
    /// the first. Never unmapped: tests are short-lived.
    fn page_then_guard() -> usize {
        unsafe {
            let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
            let map = libc::mmap(
                std::ptr::null_mut(),
                2 * page,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(map, libc::MAP_FAILED);
            assert_eq!(
                libc::mprotect(map.cast::<u8>().add(page).cast(), page, libc::PROT_NONE),
                0
            );
            map as usize
        }
    }

    #[test]
    fn the_platform_reader_refuses_unreadable_memory_and_reads_readable() {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let mapped = page_then_guard();
        assert_eq!(unsafe { read_frame_record(16) }, None);
        assert_eq!(unsafe { read_frame_record(mapped + page) }, None);
        unsafe {
            *(mapped as *mut usize) = 0x1234;
            *((mapped + WORD) as *mut usize) = 0x5678;
        }
        assert_eq!(unsafe { read_frame_record(mapped) }, Some((0x1234, 0x5678)));
    }

    #[test]
    fn a_walk_into_a_guard_page_ends_without_faulting() {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let mapped = page_then_guard();
        unsafe {
            // One record whose caller's frame pointer is in the guard page.
            *(mapped as *mut usize) = mapped + page;
            *((mapped + WORD) as *mut usize) = 0x2008;
        }
        let regs = Registers {
            pc: 0x1000,
            sp: mapped,
            fp: Some(mapped),
        };
        assert_eq!(
            collect(
                regs,
                Memory {
                    read_record: read_frame_record,
                    read_instruction: read_test_call,
                }
            ),
            vec![0x1000, 0x2007]
        );
    }

    #[test]
    #[serial]
    fn finds_this_binary_as_the_engine_and_measures_offsets_from_its_base() {
        reset_images_for_test();
        let own = refresh_images as *const () as usize;
        assert_eq!(classify(own), None);

        refresh_images();
        let (kind, offset) = classify(own).expect("our own code is in the engine image");
        assert_eq!(kind, CrashImageKind::Engine);
        assert!(offset > 0 && (offset as usize) < own);
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "android"
        ))]
        {
            let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
            let ok = unsafe { libc::dladdr(own as *const libc::c_void, &mut info) };
            assert_ne!(ok, 0);
            assert_eq!(offset, (own - info.dli_fbase as usize) as u64);
        }
        // Another function in the same image is measured from the same base.
        let other = classify as *const () as usize;
        let (_, other_offset) = classify(other).unwrap();
        assert_eq!(
            other as i128 - own as i128,
            other_offset as i128 - offset as i128
        );
        // A stack address is in no image.
        let local = 0u8;
        assert_eq!(classify(&local as *const u8 as usize), None);
        reset_images_for_test();
    }

    /// Delivers a real signal and captures from the kernel's `ucontext`. Only
    /// on arm64 macOS, where the ABI guarantees a frame-pointer chain through
    /// libsystem back into this test.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[serial]
    fn captures_engine_frames_from_a_real_signal_context() {
        use std::sync::atomic::AtomicU8;

        static COUNT: AtomicU8 = AtomicU8::new(0);
        static FIRST_KIND: AtomicU8 = AtomicU8::new(0);
        extern "C" fn handler(
            _sig: libc::c_int,
            _info: *mut libc::siginfo_t,
            ucontext: *mut libc::c_void,
        ) {
            let mut kinds = [0u8; MAX_CRASH_FRAMES];
            let mut offsets = [0u64; MAX_CRASH_FRAMES];
            let count = unsafe { capture(ucontext, &mut kinds, &mut offsets) };
            COUNT.store(count, Ordering::SeqCst);
            FIRST_KIND.store(kinds[0], Ordering::SeqCst);
        }

        refresh_images();
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigemptyset(&mut sa.sa_mask);
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGUSR1, &sa, &mut old);
            libc::raise(libc::SIGUSR1);
            libc::sigaction(libc::SIGUSR1, &old, std::ptr::null_mut());
        }
        assert!(COUNT.load(Ordering::SeqCst) > 0);
        assert_eq!(
            FIRST_KIND.load(Ordering::SeqCst),
            CrashImageKind::Engine as u8
        );
        reset_images_for_test();
    }

    #[test]
    #[serial]
    fn capture_keeps_engine_release_patch_and_host_frames() {
        reset_images_for_test();
        ENGINE.set(Some((0x10_0000, 0x20_0000, 0x10_0000)));
        RELEASE.set(Some((0x40_0000, 0x50_0000, 0x3f_f000)));
        PATCH.set(Some((0x60_0000, 0x70_0000, 0x60_0000)));
        HOST.set(Some((0x80_0000, 0x90_0000, 0x80_0000)));
        let stack = fake_stack(&[0x9998, 0x40_1004, 0x60_0104, 0x80_0204, 0x10_2004]);
        let mut kinds = [0u8; MAX_CRASH_FRAMES];
        let mut offsets = [0u64; MAX_CRASH_FRAMES];
        let count = capture_from(
            regs_on(&stack, 0x10_0040),
            TEST_MEMORY,
            &mut kinds,
            &mut offsets,
        );
        assert_eq!(count, 5);
        assert_eq!(
            &kinds[..5],
            &[
                CrashImageKind::Engine as u8,
                CrashImageKind::Release as u8,
                CrashImageKind::Vmcode as u8,
                CrashImageKind::Host as u8,
                CrashImageKind::Engine as u8,
            ]
        );
        assert_eq!(&offsets[..5], &[0x40, 0x2003, 0x103, 0x203, 0x2003]);
        reset_images_for_test();
    }

    #[test]
    #[serial]
    fn capture_stops_at_the_frame_limit() {
        reset_images_for_test();
        ENGINE.set(Some((0x10_0000, 0x20_0000, 0x10_0000)));
        let stack = fake_stack(&[0x10_1004; MAX_CRASH_FRAMES * 2]);
        let mut kinds = [0u8; MAX_CRASH_FRAMES];
        let mut offsets = [0u64; MAX_CRASH_FRAMES];
        let count = capture_from(
            regs_on(&stack, 0x10_0040),
            TEST_MEMORY,
            &mut kinds,
            &mut offsets,
        );
        assert_eq!(usize::from(count), MAX_CRASH_FRAMES);
        reset_images_for_test();
    }

    #[test]
    fn a_range_whose_base_is_above_its_start_is_refused() {
        let image = ImageRange::new();
        image.set(Some((0x1000, 0x2000, 0x1800)));
        assert_eq!(image.offset_of(0x1100), None);
    }

    #[test]
    fn recognizes_arm64_calls() {
        for call in [
            0x9400_0000, // bl .
            0x97ff_ffff, // bl .-4
            0xd63f_0100, // blr x8
            0xd63f_03c0, // blr x30
            0xd63f_081f, // blraaz x0
            0xd63f_0e3f, // blrabz x17
            0xd73f_0811, // blraa x0, x17
            0xd73f_0c11, // blrab x0, x17
            0x1000_0020, // adr x0, #4
            0x1000_0030, // adr x16, #4
            0x1000_003e, // adr x30, #4
        ] {
            assert!(is_arm64_call(call), "{call:#x}");
        }
        for other in [
            0x1400_0000, // b .
            0xd61f_0200, // br x16
            0xd65f_03c0, // ret
            0xa9bf_7bfd, // stp x29, x30, [sp, #-16]!
            0xd503_201f, // nop
            0x1000_0000, // adr x0, #0
            0x1000_0040, // adr x0, #8
            0x3000_0020, // adr x0, #5
            0x9000_0020, // adrp x0, #0x1000
            0x0000_0000,
        ] {
            assert!(!is_arm64_call(other), "{other:#x}");
        }
    }

    /// Dart's arm64 FFI trampoline builds an exit frame whose saved return
    /// address immediately follows `adr <Xd>, #4`; the walker must continue
    /// past that frame to reach the Dart callers above it.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn walks_through_dart_ffi_exit_frame_adr() {
        unsafe fn ffi_exit_frame_code(address: usize) -> Option<u32> {
            Some(if address == 0x2004 {
                0x1000_003e // adr x30, #4
            } else {
                0x9400_0000 // bl .
            })
        }
        let stack = fake_stack(&[0x1004, 0x2008, 0x300c]);
        let memory = Memory {
            read_record: read_test_record,
            read_instruction: ffi_exit_frame_code,
        };
        assert_eq!(
            collect(regs_on(&stack, 0x1000), memory),
            vec![0x1000, 0x1003, 0x2007, 0x300b]
        );

        // An adr with any offset other than #4 still ends the walk.
        unsafe fn non_exit_adr_code(address: usize) -> Option<u32> {
            Some(if address == 0x2004 {
                0x1000_0040 // adr x0, #8
            } else {
                0x9400_0000 // bl .
            })
        }
        let memory = Memory {
            read_record: read_test_record,
            read_instruction: non_exit_adr_code,
        };
        assert_eq!(
            collect(regs_on(&stack, 0x1000), memory),
            vec![0x1000, 0x1003]
        );
    }

    /// A return address with no call before it ends the walk on arm64: a
    /// frame pointer register reused as a general register in code built
    /// without frame pointers.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn ends_the_walk_at_a_return_address_not_after_a_call() {
        unsafe fn call_except_before_0x2008(address: usize) -> Option<u32> {
            Some(if address == 0x2004 {
                0xa9bf_7bfd
            } else {
                0x9400_0000
            })
        }
        let stack = fake_stack(&[0x1004, 0x2008, 0x300c]);
        let memory = Memory {
            read_record: read_test_record,
            read_instruction: call_except_before_0x2008,
        };
        assert_eq!(
            collect(regs_on(&stack, 0x1000), memory),
            vec![0x1000, 0x1003]
        );

        // Unreadable code or a misaligned address ends it too.
        unsafe fn unreadable(_address: usize) -> Option<u32> {
            None
        }
        let memory = Memory {
            read_record: read_test_record,
            read_instruction: unreadable,
        };
        assert_eq!(collect(regs_on(&stack, 0x1000), memory), vec![0x1000]);
        let misaligned = fake_stack(&[0x1006]);
        assert_eq!(
            collect(regs_on(&misaligned, 0x1000), TEST_MEMORY),
            vec![0x1000]
        );
    }

    /// The return address of a leaf call, still in `x30`.
    #[cfg(target_arch = "aarch64")]
    #[inline(never)]
    fn own_return_address() -> usize {
        let lr: usize;
        unsafe {
            std::arch::asm!("mov {0}, x30", out(reg) lr, options(nomem, nostack, preserves_flags));
        }
        lr
    }

    /// Reads real code: the instruction before a real return address is a
    /// call.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn a_real_return_address_follows_a_call() {
        let ret = strip_pointer_auth(own_return_address());
        assert!(follows_call(ret, PROCESS_MEMORY), "{ret:#x}");
        let entry = is_arm64_call as *const () as usize;
        assert!(unsafe { read_instruction(entry) }.is_some());
    }

    #[test]
    fn reads_an_instruction_of_this_process() {
        let word: u32 = 0xd63f_0100;
        assert_eq!(
            unsafe { read_instruction(&word as *const u32 as usize) },
            Some(0xd63f_0100)
        );
        assert_eq!(unsafe { read_instruction(16) }, None);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn strips_nothing_from_an_unsigned_address() {
        let addr = strip_pointer_auth as *const () as usize;
        assert_eq!(strip_pointer_auth(addr), addr);
    }
}
