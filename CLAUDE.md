- Issues for this repo live in `shorebirdtech/shorebird`, labels `updater` and `package_code_push`. PRs come here.
- Rust tests that call `shorebird_init` need `#[serial]`: the config is a global.
- `library/include/*.h` come from `cbindgen` in `library/build.rs`; `updater_bindings.g.dart` comes from `ffigen`. Don't hand-edit either.
- Fail open: any error leaves the app on its installed version.
- `fixtures/` freezes updater behavior as JSON cases replayed through the C API by `library_test_hooks/tests/fixture_corpus.rs`; see `fixtures/README.md`. An intended behavior change updates its case in the same PR.
- Keep PRs reviewable. A small PR can carry a little cleanup next to its change; once a PR gets large, split it along its seams: a refactor with no behavior change, general improvements (fixes, cleanups, tests of existing code, simplifications), and each separate behavior change. Improvements land first: we always want them, and may not want the feature. A change keeps its own tests and fixture updates in its PR; a feature that needs an improvement builds on that PR's branch.

## Shorebird is a guest in the app

The updater runs inside every customer's app, beside code and plugins we can't see. Shorebird never claims a resource that has one slot per process or app where the last writer wins, such as Android's process state summary (`setProcessStateSummary`): we'd overwrite the app's or a plugin's, or they ours, and neither would know. A design that needs one finds another way or drops the feature, and says so in the design. Signal handlers and uncaught-exception or crash handlers have one slot too, but by convention they're chained, as crash reporters do: keep the previous handler and call it, never replace it. Any we add must chain.

## FFI compatibility

The Dart package and the Rust library in the engine ship independently, in either skew, with no version negotiation; the pubspec's Flutter SDK floor bounds only the oldest engine. Every change to `library/src/c_api/dart.rs` states its fallback for both skews. `c_api/engine.rs` ships with the engine and is exempt.

- Dart probes a new C symbol (`DynamicLibrary.providesSymbol` or a guarded lookup) before calling it and falls back when absent; ffigen bindings throw on a missing symbol.
- Existing structs, `UpdateResult` included, have frozen layouts. New data goes in a new struct from a new symbol.
- Existing symbols never change behavior.
- Status codes are append-only, never renumbered. Add only error codes: old Dart treats any code outside its success allowlist as failure. `SHOREBIRD_UPDATE_IN_PROGRESS` (4) is the one existing exception.
- Failure categories stay internal until a structured-result symbol exposes them; see `FailureCategory` in `library/src/updater.rs` and `NetworkError` in `library/src/network.rs`.

## In the engine

- The engine (shorebirdtech/flutter, 3.41.7 and later) builds libupdater from GN: `engine/src/flutter/shell/common/shorebird/build_rust_updater.gni`, using the NDK directly. Two settings, kept in sync by hand, leave it out: `shorebird_updater_supported` there decides whether libupdater links, and `SHOREBIRD_PLATFORM_SUPPORTED` (`common/config.gni`) picks `NoOpUpdater` over the real one. On `shorebird/dev` debug engines leave it out; released lines may still link it into debug engines.
- Arm64 iOS simulator engines build `aarch64-apple-ios-sim`, so CI runs clippy on that target too.
- Without libupdater, `shorebird_code_push` behaves like stock Flutter: 1.0.0 and later call `shorebird_current_boot_patch_number` in the constructor and go no-op on any error; 0.1.x catches the failure on each call.

## Patch downloads

- Patches are zstd/bipatch, never zip. The only zip reading is `library/src/android.rs`: it parses the OS-installed, signed APK and maps `libapp.so` (or inflates it in memory if compressed), never writing entries to disk. Zip path-traversal advisories don't reach it; parsing or inflating ones could, on that trusted input.
- The updater sends `Accept-Encoding: identity` and builds its HTTP client without gzip, so resume offsets are always raw bytes. `cdn.shorebird.cloud` serves patch files as stored, too.
- Resume is standard HTTP (RFC 9110 §14). When the response headers arrive, the updater records the object's size and `ETag` in the patch's `Downloading` state, before writing a byte. A file on disk of that size is complete however the attempt ended (killed, a failed state write, a transport error after the last byte), and is never resumed past its end. A resume sends `Range: bytes=<on disk>-` plus `If-Range: <ETag>`; a `206` appends only if its `Content-Range` starts at that offset, and any `200` starts the file fresh. A `416` whose `Content-Range: bytes */N` equals the bytes on disk means the file is complete; any other `416`, or a `206` for the wrong range, discards the file and downloads it whole in the same attempt. A fresh start deletes any old file before its request. An interrupted download resumes on the next download attempt.
- Every step that changes the disk during download or install calls `crash_point` (`library/src/crash_point.rs`) right after it; `every_crash_point_recovers` kills an update at each one in turn and checks the next launch installs. A new disk step needs the call.
- `HEAD` on the CDN returns `405`; probe it by hand with `curl -sS -D - -o /dev/null <url>`.

## HTTP

- iOS, macOS and Android send requests through the engine's client, on the platform's HTTP stack; every other target uses `ureq` on rustls (`library/src/http.rs`).
- Don't write a Shorebird-owned HTTP client or response parser; use the platform's stack or a widely used, fuzzed library. A device-installed root (an MDM profile, a TLS-inspecting proxy) or a wrongly issued certificate gets past TLS, so the parser sees untrusted bytes before any patch hash or signature check.

## Landing a PR

Land with `--admin` once, at the head commit:

- a separate agent's adversarial review of the full diff is posted as a PR comment, its blockers fixed or answered;
- a maintainer has LGTM'd (`lgtm` comment, approval, or they opened the PR). Agents never post `lgtm` or approve. Rebases and small fixes keep an LGTM; a scope change needs a new one;
- `gh pr checks <N> --required` is all green, nothing pending, no review thread open. Check right before merging.

```sh
gh pr merge <N> --admin --squash --match-head-commit <full sha>
```
