# Boot State Machine

## Overview

The Shorebird updater manages over-the-air code updates for Flutter
applications. A critical part of this is the **boot state machine**, which
tracks:
- Which patch should be loaded on app start
- Which patch this process is running
- Whether a patch booted successfully
- Automatic rollback if a patch crashes during boot

## State Variables

### Persisted to Disk

Release-level pointers live in `pointers.json` (`ReleasePointers` in
`cache/lifecycle.rs`):

| Variable | Type | Description |
|----------|------|-------------|
| `next_boot_patch` | `Option<usize>` | The patch to boot on next app start. Set when a patch is installed. |
| `last_booted_patch` | `Option<usize>` | The patch that last completed a successful boot cycle. Our "known good" state. |
| `currently_booting_patch` | `Option<usize>` | Boot breadcrumb: set when boot starts and again when the root isolate launches, cleared while paused and on success/failure. If set on init, the previous boot crashed. |
| `boot_started_at` | `Option<u64>` | When the breadcrumb was set. Ties a crash record to the boot that wrote it, and is reported in failure events. |
| `boot_retries` | `Option<{patch, deaths}>` | Consecutive boots of one patch that died with no crash seen. Omitted when none. Cleared by a successful boot or a recorded failure. |

The boot watch (`boot_watch.rs`) adds one more file, `boot_crash.txt`, written
only by the signal handler when a fatal signal arrives during a boot, and
removed at the next init.

Each patch has its own lifecycle state in `patches/{N}/state.json`
(`PatchState`): `Downloading`, `Downloaded`, `Installed`, or `Bad`. A `Bad`
tombstone survives cleanup, so a patch that failed is never retried within the
release.

### In-Memory (Session-Scoped)

| Variable | Description |
|----------|-------------|
| `UpdateConfig` | Global config set once via `init()`. Contains app ID, paths, network hooks, etc. |
| `running_patch` | The patch this process is using. Set at `report_launch_start()`, surfaced to Dart as `shorebird_current_boot_patch_number` and sent on patch checks as `current_patch_number`. Survives a server-driven rollback of the running patch (the process is still using it) and resets on every process start. |

## Boot Lifecycle

### Happy Path

```
[Process Start]
       │
       ▼
    init()                                        ConfigureShorebird()
       │
       ├─► Check currently_booting_patch
       │   └─► If set: previous boot died. Crash record for that boot → mark
       │       patch Bad, fall back. None → retry it (up to MAX_BOOT_RETRIES)
       │
       ▼
    Engine validates and gets next_boot_patch path
       │   └─► If invalid: mark patch Bad, fall back, queue failure event
       │
       ▼
    ResolveIsolateData() resolves the isolate snapshot
       │
       └─► report_launch_start()  [once per process, guarded in the engine]
       │   ├─► running_patch = next_boot_patch
       │   ├─► currently_booting_patch = next_boot_patch
       │   └─► watch the boot for a fatal signal
       │
       ▼
    Shell::Shell() constructor, Dart VM created
       │
       └─► report_launch_paused()  [once per process, guarded in the engine]
       │   ├─► currently_booting_patch = None (nothing promoted)
       │   └─► stop watching
       │
       ▼
    Shell::RunEngine(), just before Engine::Run()
       │
       └─► report_launch_resumed()  [once per process, guarded in the engine]
       │   ├─► currently_booting_patch = running_patch
       │   └─► watch the boot again
       │
       ▼
    Engine::Run() returns: root isolate created from the snapshot
       │
       └─► report_launch_success()  [once per process, guarded in the engine]
       │   ├─► last_booted_patch = currently_booting_patch
       │   ├─► currently_booting_patch = None, boot_retries = None
       │   ├─► cleanup of patches older than last_booted_patch
       │   └─► stop watching
       │
       └─► start_update_thread()  [if auto_update, started by the engine]
       │   └─► patch check reports running_patch
       │
       ▼
    [App Running - Dart code executing]
```

### Crash Recovery

A process can die while booting for reasons that aren't the patch: Android's
low-memory killer, a user swiping the app away, iOS jetsam or its launch
watchdog. Those arrive as `SIGKILL`, which no handler sees. A crash arrives as
a signal we can catch. So while a boot is in progress (the same window as the
breadcrumb), the updater's signal handler for `SIGSEGV`, `SIGBUS`, `SIGABRT`,
`SIGILL` and `SIGTRAP` writes `boot_crash.txt` (the patch, the boot's
`boot_started_at`, the signal) before it chains to the previous handler. The
handlers are installed on Unix only (Android, iOS, macOS, Linux) and chain
like any crash reporter's; elsewhere nothing is recorded.

If the app dies between `report_launch_start()` and
`report_launch_paused()`, or between `report_launch_resumed()` and the
outcome (`report_launch_success()` or `report_launch_failure()`):

1. Process dies with `currently_booting_patch` still set on disk
2. New process starts, calls `init()`
3. `handle_prior_boot_failure_if_necessary()` sees `currently_booting_patch` is
   set
4. **Crash record for this boot** (same patch and `boot_started_at`): marks
   the patch `Bad { BootCrash }`, clears the breadcrumb and recomputes
   `next_boot_patch` (`last_booted_patch` if it is still `Installed`,
   otherwise the base release). Queues `__patch_install_failure__` with
   `death=crash,signal=N`.
5. **No crash record**: a kill, or a crash our handler never saw (a crash
   reporter that ends the process itself, an uncaught Java exception, which
   Android ends with `SIGKILL`, a platform with no handler). Clears the
   breadcrumb, keeps the patch next boot and counts the death in
   `boot_retries`, queuing a `boot_death_retried` diagnostic. The death after
   `MAX_BOOT_RETRIES` (2) in a row is handled as in 4, with
   `death=no_crash_seen,deaths=3`. A patch that crashes in a way we can't see
   costs the user at most two more failed launches than one we can.
6. Removes `boot_crash.txt`.

An engine that is built and never run (add-to-app) stops at paused, with
nothing armed: a process that ends there doesn't mark the patch `Bad`. A
later engine's run resumes and reports the launch.

### Patch Load Failure

If the engine cannot load the patch snapshot after `report_launch_start()`
(`TryLoadFromPatch()` in `runtime/shorebird/patch_cache.cc`), it calls
`report_launch_failure()` and boots the base image. The patch is marked
`Bad` immediately rather than on the next launch, so the process is not left
believing it is running a patch while base code executes.

## Implementation Details

### Where the Engine Makes These Calls

All calls go through the `Updater` shim in
`shell/common/shorebird/updater.h`. The shim owns the once-per-process guards
and the ordering; the Rust library does not guard these calls itself.

- **`report_launch_start()`**: `ResolveIsolateData()` in
  `runtime/dart_snapshot.cc`, when the engine resolves the isolate snapshot
  it is about to load.
- **`report_launch_paused()`**: the `Shell::Shell()` constructor in
  `shell/common/shell.cc`, when the Dart VM was created.
- **`report_launch_resumed()`**: `Shell::RunEngine()`, just before
  `Engine::Run()`.
- **`report_launch_success()`** / **`report_launch_failure()`**:
  `Shell::RunEngine()`, depending on whether `Engine::Run()` launched the root
  isolate. `report_launch_failure()` is also called from the `Shell::Shell()`
  constructor when the Dart VM wasn't created, and from `TryLoadFromPatch()`
  on a patch load failure.
- **`start_update_thread()`**: from the shim, after the success report or
  after a failed `Engine::Run()`, when `init()` succeeded and auto-update is
  enabled.

### Why This Placement Matters

`ConfigureShorebird()` means an engine might boot; the launch reports mean an
engine did boot. Every lifecycle side effect keys off the launch reports:

1. **`report_launch_start()` at snapshot resolution**: A `FlutterEngineGroup`
   or add-to-app host that calls `ConfigureShorebird()` without creating a
   Shell never resolves a snapshot, so it does not record a boot that never
   happened and cannot trigger false crash detection.

2. **`report_launch_success()` when `Engine::Run()` returns**: the root
   isolate group has been created from the patch's snapshot, so a patch
   that aborts while it loads is never recorded as booted. Paused and
   resumed keep an engine that is built and never run from leaving the
   patch armed. `main` runs on a later UI task, after success; the only
   Dart from the patch that runs first is the plugin registrant
   (`registerWith` of Dart plugins), inside `Engine::Run`, while armed.

3. **The update thread after `report_launch_success()`**: The thread must not
   run while a boot is in progress. Its patch check reports `running_patch`,
   which is only set at `report_launch_start()`; a check sent earlier omits
   `current_patch_number`. And an install that completes during a first boot
   would retire the patch being booted (`promote_to_next_boot` only protects
   `last_booted_patch`) and leave the breadcrumb naming a patch that never
   ran. After success the booted patch is `last_booted_patch`, so installs
   are safe. There is no reason to check earlier: an update only applies at
   the next launch.

### Invariants

1. **Config is set once per process**: `set_config()` returns error if already
   set
2. **Crash recovery runs once per process**: Only on first successful `init()`
3. **One boot cycle per process**: The engine's `Updater` shim calls
   `report_launch_start()`, `report_launch_paused()`,
   `report_launch_resumed()` and `report_launch_success()` /
   `report_launch_failure()` at most once each, so a second engine in the same
   process (add-to-app) cannot re-report a boot or relabel the running patch
4. **One update thread per process**: Started once the launch outcome is
   reported, not per engine
5. **State is persisted atomically**: Each state change writes to disk
   immediately
6. **Bad patches are permanent**: A `Bad` tombstone is never retried for this
   release
7. **A seen crash is never retried**: a boot death with a crash record marks
   the patch `Bad` at once; only deaths with no crash seen are retried, at most
   `MAX_BOOT_RETRIES` times in a row

## API Behavior

### `init()`
- Sets global config (once per process, subsequent calls return
  `AlreadyInitialized`)
- Calls `handle_prior_boot_failure_if_necessary()` only on first init
- Does NOT run crash recovery if config already initialized

### `report_launch_start()`
- Sets `running_patch` to `next_boot_patch` (or the base release when there is
  none)
- If `next_boot_patch` exists, sets `currently_booting_patch`
- In production, called only once per process; the engine guards it

### `report_launch_success()`
- Clears `currently_booting_patch`
- Sets `last_booted_patch` and cleans up older patches
- Subsequent calls are no-ops if `currently_booting_patch` is None

### `report_launch_paused()`
- Clears `currently_booting_patch` without promoting it, only if it names
  the running patch (another process's boot stays armed)
- No-op without a running patch, without loading the state

### `report_launch_resumed()`
- Sets `currently_booting_patch` to `running_patch`, which must be
  `Installed`, whatever `next_boot_patch` says by now
- No-op without a running patch (base release, or after a reported failure),
  and once this process reported its outcome
- If arming fails (the state can't be written, the patch isn't `Installed`),
  the error is logged and nothing is armed: success then promotes nothing that
  launch, and a crash in `Engine::Run` isn't detected. It fails open, and the
  next launch arms again at start

### `report_launch_failure()`
- Marks `currently_booting_patch` as `Bad`
- Falls back to previous good state
- Queues failure event for server

## Multiple Processes (Android)

If multiple processes access the same state file:
- Each process has its own Java `initCalled` flag
- Each process has its own Rust global config
- BUT they share the same on-disk state files

Two advisory file locks in the app storage directory (`storage_dir`, next to the
state files; `library/src/cache/state_lock.rs`) keep them from corrupting each
other:
- `state.lock` is held across each load, mutate and save of the state files.
  A process waits at most 500 ms per acquisition (startup takes it several
  times) for it, then goes on unlocked rather than hang its main thread. If the
  file can't be opened or locked, it goes on unlocked at once.
- `update.lock` is held for a whole update (`update_internal`: queued-event
  flush, patch check, download, install, rollback handling). Nothing waits on
  it: a process that can't take it skips the update and returns
  `UpdateAlreadyInProgress` (`SHOREBIRD_UPDATE_IN_PROGRESS` to Dart). Startup
  also tries it (without waiting) before sweeping orphaned patch directories,
  and skips the sweep if an update is running. It must stay non-blocking: an
  update holds `update.lock` then waits for `state.lock`, startup holds
  `state.lock` then tries `update.lock`.

The locks make each load, mutate and save exclusive across processes, best
effort; crash-safe writes come from write-then-rename (`cache/disk_io.rs`). They
don't give each process its own boot state: `currently_booting_patch` is one
field shared by every process, so the order of events across processes still
matters:
1. **Missed crash.** Process A and process B both boot patch N and set
   `currently_booting_patch`. A reports success and clears the flag; B then
   crashes during boot. Nothing is armed, so the crash goes undetected.
2. **False boot death.** Process A is still booting patch N (flag set) when
   process B starts. B's init sees the flag and, with no crash record, counts
   it as a death with no crash seen: N is retried, but the third such death in
   a row (`MAX_BOOT_RETRIES`) marks it bad. Nothing checks whether the process
   that set the flag is still alive.

## Testing

Unit tests in `library/src/updater.rs` verify the boot state machine:

- `multi_engine_tests::multi_engine_false_positive_rollback`: Demonstrates what
  happens if `report_launch_start()` is called twice in one process (a death
  the next launch would count against the patch), which is why the engine
  guards the call
- `multi_engine_tests::interleaved_boot_calls_success_clears_flag`: Verifies
  that `report_launch_success()` properly clears the booting flag
- `state_recovery_tests`: Crash recovery on init
- `patch_check_current_patch_number_tests`: Patch checks carry `running_patch`

The Rust API does not guard against multiple `report_launch_start()` calls, so
the Rust-level tests demonstrate behavior that can only occur if the engine's
guard is bypassed. Engine-side ordering (one thread per process, thread only
after success) is tested in the engine's `Updater` unit tests in `shell/common/shorebird/`.
