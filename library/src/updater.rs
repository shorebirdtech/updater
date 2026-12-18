// This file's job is to be the Rust API for the updater.

use std::fmt::{Debug, Display, Formatter};
use std::fs::{self};
use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::file_errors::{FileOperation, IoResultExt};
use anyhow::{Context, Result};

use crate::cache::lifecycle::{self, BadReason, DownloadAction, SkipReason};
use crate::cache::{PatchInfo, StateLock, UpdaterState};
use crate::config::{set_config, with_config, UpdateConfig};
use crate::events::{EventType, PatchEvent};
use crate::logging::init_logging;
use crate::network::{download_to_path, patches_check_url, NetworkHooks, PatchCheckRequest};
use crate::updater_lock::{with_updater_thread_lock, UpdaterLockState};
use crate::yaml::YamlConfig;

// Expose testing_reset_config for in-crate unit tests (under #[cfg(test)])
// and for the `library_test_hooks` sibling crate (under feature = "test-hooks").
pub use crate::cache::asset_manifest::{
    asset_files_path, asset_path_for_key, blob_url, is_poison_asset_key, is_valid_sha256_hex,
    manifest_path, validate_asset_key, PatchAssetEncoding, PatchAssetEntry, PatchAssetManifest,
    POISON_ASSET_KEYS, SUPPORTED_VERSION,
};
#[cfg(any(test, feature = "test-hooks"))]
pub use crate::config::testing_reset_config;
#[cfg(test)]
pub use crate::network::{DownloadToPathFn, PatchCheckRequestFn};
pub use crate::network::{Patch, PatchAssetManifestRef, PatchCheckResponse};

#[derive(Debug, PartialEq)]
pub enum UpdateStatus {
    NoUpdate,
    UpdateInstalled,
    UpdateHadError,
    UpdateIsBadPatch,
    // Another update was already in progress when this call was made. The
    // already-running update will continue; the caller did not start a new
    // one. This is a benign outcome, not an error.
    UpdateInProgress,
}

impl Display for UpdateStatus {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateStatus::NoUpdate => write!(f, "No update"),
            UpdateStatus::UpdateInstalled => write!(f, "Update installed"),
            UpdateStatus::UpdateHadError => write!(f, "Update had error"),
            UpdateStatus::UpdateIsBadPatch => write!(
                f,
                "Update available but previously failed to install. Not installing."
            ),
            UpdateStatus::UpdateInProgress => write!(f, "Update already in progress"),
        }
    }
}

/// Whether a patch is OK to install, and if not, why.
pub enum ShouldInstallPatchCheckResult {
    PatchOkToInstall,
    PatchKnownBad,
    PatchAlreadyInstalled,
}

/// Returned when a call to `init` is not successful. These indicate that the specific call to
/// `init` was not successful, but the library may still be in a valid state (e.g., if
/// `AlreadyInitialized` is returned, the library is still initialized). Callers can safely ignore
/// these errors if they are not interested in the specific reason why `init` failed.
#[derive(Debug, PartialEq)]
pub enum InitError {
    InvalidArgument(String, String),
    AlreadyInitialized,
    FailedToCleanUpFailedPatch,
    /// The app is configured with a patch public key but the engine
    /// registered no signature verifier, so patches could not be checked.
    NoSignatureVerifier,
}

impl std::error::Error for InitError {}

impl Display for InitError {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            InitError::InvalidArgument(name, value) => {
                write!(f, "Invalid Argument: {name} -> {value}")
            }
            InitError::AlreadyInitialized => write!(f, "Shorebird has already been initialized."),
            InitError::FailedToCleanUpFailedPatch => {
                write!(f, "Failed to clean up after a failed patch.")
            }
            InitError::NoSignatureVerifier => write!(
                f,
                "A patch public key is configured but no signature verifier is registered."
            ),
        }
    }
}

/// Returned when a function that is part of the update lifecycle fails.
#[derive(Debug, PartialEq)]
pub enum UpdateError {
    InvalidState(String),
    BadServerResponse,
    FailedToSaveState,
    ConfigNotInitialized,
    UpdateAlreadyInProgress,
    /// A patch was downloaded but could not be turned into a usable artifact:
    /// its bytes failed to decompress, or the installed result did not match
    /// the expected hash. Distinct from a transient download failure — this is
    /// deterministic for the given patch on this device.
    CorruptPatch,
    /// The offered patch's signature was missing or did not verify against
    /// the app's configured `patch_public_key`.
    InvalidSignature,
}

impl std::error::Error for UpdateError {}

impl Display for UpdateError {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            UpdateError::InvalidState(msg) => write!(f, "Invalid State: {msg}"),
            UpdateError::FailedToSaveState => write!(f, "Failed to save state"),
            UpdateError::BadServerResponse => write!(f, "Bad server response"),
            UpdateError::ConfigNotInitialized => write!(f, "Config not initialized"),
            UpdateError::UpdateAlreadyInProgress => {
                write!(f, "Update already in progress")
            }
            UpdateError::CorruptPatch => write!(f, "Downloaded patch was invalid"),
            UpdateError::InvalidSignature => write!(f, "Patch signature could not be verified"),
        }
    }
}

/// A coarse, stable classification of an update failure.
///
/// This is internal enabling work for the categorized-failure surface planned
/// in the `shorebird_code_push` v3 PRD (Change #7: a sealed
/// `Failed{category, code, retryable}` with telemetry-stable `code` strings).
/// It is deliberately kept *off* the C ABI for now: the FFI already flattens
/// every failure to `SHOREBIRD_UPDATE_ERROR`, and v3 will expose categories via
/// a new structured-result symbol rather than by overloading the existing one
/// (which the PRD rules out as a transitional shape). Today this is consumed
/// only to enrich the server-bound failure diagnostic event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCategory {
    /// Never reached the server (offline, DNS, connection, transport IO).
    Network,
    /// The server was reached but responded with an error, or the response was
    /// unusable.
    Server,
    /// The device is out of storage.
    OutOfSpace,
    /// The updater lacks a filesystem permission it needs.
    PermissionDenied,
    /// A filesystem error that is neither out-of-space nor permission-related.
    Filesystem,
    /// A downloaded patch failed to decompress or did not match its hash.
    CorruptPatch,
    /// The offered patch's signature was missing or did not verify.
    InvalidSignature,
    /// Not yet classified.
    Unknown,
}

impl FailureCategory {
    /// A short, stable identifier safe to use as a telemetry key. These strings
    /// are a contract with our dashboards — treat them as append-only.
    pub fn code(self) -> &'static str {
        match self {
            FailureCategory::Network => "network",
            FailureCategory::Server => "server",
            FailureCategory::OutOfSpace => "out_of_space",
            FailureCategory::PermissionDenied => "permission_denied",
            FailureCategory::Filesystem => "filesystem",
            FailureCategory::CorruptPatch => "corrupt_patch",
            FailureCategory::InvalidSignature => "invalid_signature",
            FailureCategory::Unknown => "unknown",
        }
    }

    /// Whether retrying the update later is likely to succeed without any user
    /// or developer intervention. Transient (network/server) failures are
    /// retryable and auto-retried on the next launch; local-state failures are
    /// not. This is the signal behind v3's customer-facing `retryable` axis.
    pub fn retryable(self) -> bool {
        match self {
            FailureCategory::Network | FailureCategory::Server => true,
            FailureCategory::OutOfSpace
            | FailureCategory::PermissionDenied
            | FailureCategory::Filesystem
            | FailureCategory::CorruptPatch
            | FailureCategory::InvalidSignature => false,
            // Be conservative: an unclassified failure might be transient. A
            // genuinely permanent one will simply fail again and re-report.
            FailureCategory::Unknown => true,
        }
    }
}

/// Classifies an update failure by walking the `anyhow` error chain for the
/// typed errors our origins attach. A failed request is always `Network` or
/// `Server`. Otherwise unambiguous OS error kinds win regardless of which
/// layer raised them, so e.g. a disk-full while inflating a patch is reported
/// as `OutOfSpace` rather than `CorruptPatch`.
pub fn classify_failure(err: &anyhow::Error) -> FailureCategory {
    // A failed request is a network failure, even when its cause is an OS
    // error such as PermissionDenied (Android without the INTERNET
    // permission), which step 1 would otherwise claim.
    if let Some(net) = err.downcast_ref::<crate::network::NetworkError>() {
        return match net {
            crate::network::NetworkError::Server { .. } => FailureCategory::Server,
            crate::network::NetworkError::Transport
            | crate::network::NetworkError::UnexpectedResponse => FailureCategory::Network,
        };
    }
    // 1. Unambiguous OS error kinds, wherever in the chain they occurred.
    if let Some(io) = err.downcast_ref::<std::io::Error>() {
        match io.kind() {
            std::io::ErrorKind::StorageFull => return FailureCategory::OutOfSpace,
            std::io::ErrorKind::PermissionDenied => return FailureCategory::PermissionDenied,
            _ => {}
        }
    }
    // 2. Our own typed errors.
    if let Some(update_err) = err.downcast_ref::<UpdateError>() {
        return match update_err {
            UpdateError::BadServerResponse => FailureCategory::Server,
            UpdateError::CorruptPatch => FailureCategory::CorruptPatch,
            UpdateError::InvalidSignature => FailureCategory::InvalidSignature,
            _ => FailureCategory::Unknown,
        };
    }
    // 3. Any remaining IO error is a generic filesystem problem.
    if err.downcast_ref::<std::io::Error>().is_some() {
        return FailureCategory::Filesystem;
    }
    FailureCategory::Unknown
}

// `AppConfig` is the rust API.
// However rusty api would probably used `&str` instead of `String`,
// but making `&str` from `CStr*` is a bit of a pain.
pub struct AppConfig {
    pub app_storage_dir: String,
    pub code_cache_dir: String,
    /// The host app's version, read from the platform (versionName+versionCode
    /// on Android, CFBundleShortVersionString+CFBundleVersion on iOS).
    /// The release version, unless shorebird.yaml carries one.
    pub release_version: String,
    /// The host app's bundle identifier, when the engine knows it.
    pub host_bundle_id: Option<String>,
    pub original_libapp_paths: Vec<String>,
}

pub trait ReadSeek: Read + Seek {}

/// Provides an interface to get an opaque ReadSeek object for a given path.
/// This is used to provide a way to read the patch base file on iOS and macOS.
/// Sync so the Clone-able UpdateConfig can share one behind an `Arc`.
pub trait ExternalFileProvider: Debug + Send + Sync {
    fn open(&self) -> anyhow::Result<Box<dyn ReadSeek>>;
}

// On Android we don't use a direct path to libapp.so, but rather a data dir
// and a hard-coded name for the libapp file which we look up in the
// split APKs in that datadir. On other platforms we just use a path.
#[cfg(not(any(target_os = "android", test)))]
fn libapp_path_from_settings(original_libapp_paths: &[String]) -> Result<PathBuf, InitError> {
    let first = original_libapp_paths
        .first()
        .ok_or(InitError::InvalidArgument(
            "original_libapp_paths".to_string(),
            "empty".to_string(),
        ));
    first.map(PathBuf::from)
}

/// A failure to read the updater's state, held in memory until the state
/// reads again, because the report can't be queued while it doesn't. On iOS
/// this is a launch before the device's first unlock (a background fetch,
/// a push, a location event): the state file is protected until then, so the
/// launch runs the base release whatever patch is installed.
#[derive(Debug, Clone, PartialEq)]
struct UnreadableState {
    /// When the first failed read happened, Unix seconds.
    first_failed_at: u64,
    /// Whether the engine asked which patch to boot and got an error, so
    /// this process runs the base release.
    booted_base: bool,
    /// The first failure, formatted for an event message.
    message: String,
    category: FailureCategory,
}

static UNREADABLE_STATE: Mutex<Option<UnreadableState>> = Mutex::new(None);

/// Loads the updater state. A read failure is held (see [`UnreadableState`]);
/// the first load that succeeds afterwards queues a `state_unreadable`
/// diagnostic event for it. The engine calls [`protected_data_available`] when
/// iOS unlocks the files, which makes that load.
///
/// The state is loaded under [`StateLock`], which the caller holds until it's
/// done with the state, so a load, mutate and save is exclusive across
/// processes as `with_config` makes it within one.
pub(crate) fn load_state(config: &UpdateConfig) -> anyhow::Result<(StateLock, UpdaterState)> {
    let lock = StateLock::acquire(&config.storage_dir);
    let result = UpdaterState::load_or_new_on_error(
        &config.storage_dir,
        &config.download_dir,
        &config.release_version,
        config.patch_public_key.as_deref(),
        config.patch_verification,
    );
    let mut held = UNREADABLE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    match result {
        Err(err) => {
            if held.is_none() {
                *held = Some(UnreadableState {
                    first_failed_at: crate::time::unix_timestamp(),
                    booted_base: false,
                    message: event_error_message(&err, config),
                    category: classify_failure(&err),
                });
            }
            Err(err)
        }
        Ok(mut state) => {
            if let Some(reason) = state.take_regenerated_reason() {
                let event = client_id_regenerated_event(&mut state, config, reason);
                shorebird_warn!(
                    "Updater client_id was regenerated ({}); reporting it now",
                    reason
                );
                queue_or_send_event(&mut state, config, event);
            }
            if let Some(unreadable) = held.take() {
                let event = unreadable_state_event(&mut state, config, &unreadable);
                shorebird_error!(
                    "Updater state was unreadable; reporting it now: {}",
                    event.message.as_deref().unwrap_or_default()
                );
                queue_or_send_event(&mut state, config, event);
            }
            Ok((lock, state))
        }
    }
}

/// The `state_unreadable` diagnostic for `unreadable`, made from the first
/// state that reads after it. Its patch number is the patch that state would
/// boot (0 for none), so a report with a patch is a launch that lost it.
fn unreadable_state_event(
    state: &mut UpdaterState,
    config: &UpdateConfig,
    unreadable: &UnreadableState,
) -> PatchEvent {
    let patch_number = state.next_boot_patch().map(|p| p.number);
    // The message keeps the `state_unreadable:` lead that the server's
    // readers of the `__patch_update_failure__` form match, and carries the
    // category, which diagnostics have no column for.
    let message = format!(
        "state_unreadable: booted_base={},patch_installed={},first_failed_at={},category={} ({})",
        unreadable.booted_base,
        patch_number.is_some(),
        unreadable.first_failed_at,
        unreadable.category.code(),
        unreadable.message,
    );
    PatchEvent::diagnostic(
        config,
        "state_unreadable",
        patch_number.unwrap_or(0),
        state.client_id(),
        &message,
    )
}

/// The `client_id_regenerated` diagnostic for a state that had to mint a new
/// client_id because of `reason`.
fn client_id_regenerated_event(
    state: &mut UpdaterState,
    config: &UpdateConfig,
    reason: &str,
) -> PatchEvent {
    PatchEvent::diagnostic(
        config,
        "client_id_regenerated",
        state.next_boot_patch().map(|p| p.number).unwrap_or(0),
        state.client_id(),
        &format!("client_id_regenerated: reason={reason}"),
    )
}

/// The engine calls this when the app's protected files become readable
/// (iOS `UIApplicationProtectedDataDidBecomeAvailable`, and on entering the
/// foreground, which needs an unlocked device). If a read failed earlier in
/// this process or crash reporting is enabled but not yet armed, loads the
/// state, harvests any `pending_crash.bin`, arms crash capture, and flushes
/// queued events and crash reports on a background thread. Otherwise does
/// nothing, so it is cheap to call on every foreground.
pub fn protected_data_available() {
    let pending_unreadable = UNREADABLE_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    let needs_crash_init = with_config(|config| {
        Ok(config.crash_reporting && !crate::crash_reporting::is_armed_or_paused())
    })
    .unwrap_or(false);
    if !pending_unreadable && !needs_crash_init {
        return;
    }
    let should_flush = with_config(|config| {
        let (_lock, mut state) = load_state(config)?;
        let has_pending_crash = if !config.crash_reporting || !crate::crash_reporting::is_armed() {
            sync_crash_reporting(config, &mut state)
        } else {
            false
        };
        Ok(pending_unreadable || has_pending_crash)
    })
    .unwrap_or(false);
    if should_flush {
        spawn_event_flush();
    }
}

/// Notes that this launch runs the base release because the state couldn't
/// be read to find the patch to boot.
fn note_unreadable_state_booted_base() {
    if let Some(unreadable) = UNREADABLE_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
    {
        unreadable.booted_base = true;
    }
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn testing_reset_unreadable_state() {
    *UNREADABLE_STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn with_state<F, R>(f: F) -> anyhow::Result<R>
where
    F: FnOnce(&UpdaterState) -> anyhow::Result<R>,
{
    with_config(|config| {
        let (_lock, state) = load_state(config)?;
        f(&state)
    })
}

pub fn with_mut_state<F, R>(f: F) -> anyhow::Result<R>
where
    F: FnOnce(&mut UpdaterState) -> anyhow::Result<R>,
{
    with_config(|config| {
        let (_lock, mut state) = load_state(config)?;
        f(&mut state)
    })
}

/// Initialize the updater library.
/// Takes a `AppConfig` struct and a yaml string.
/// The yaml string is the contents of the `shorebird.yaml` file.
/// The `AppConfig` struct is information about the running app and where
/// the updater should keep its cache.
pub fn init(
    app_config: AppConfig,
    file_provider: Box<dyn ExternalFileProvider>,
    yaml: &str,
) -> Result<(), InitError> {
    #[cfg(any(target_os = "android", test))]
    use crate::android::libapp_path_from_settings;

    init_logging();
    let config = YamlConfig::from_yaml(yaml)
        .map_err(|err| InitError::InvalidArgument("yaml".to_string(), err.to_string()))?;
    require_signature_verifier(&config, crate::engine_callbacks::has_signature_verifier())?;
    require_https_base_url(&config)?;

    let libapp_path = libapp_path_from_settings(&app_config.original_libapp_paths)?;
    shorebird_debug!("libapp_path: {:?}", libapp_path);
    let set_config_result = set_config(
        app_config,
        file_provider,
        libapp_path,
        &config,
        NetworkHooks::default(),
    );

    // set_config will return an error if the config is already initialized. This should not cause
    // init to fail.
    if set_config_result.is_err() {
        return Err(InitError::AlreadyInitialized);
    }

    handle_prior_boot_failure_if_necessary()
}

/// Refuses to start an app with a patch public key when nothing can check
/// signatures. Failing here leaves the app on its base release; failing later,
/// at boot validation, would mark installed patches bad and delete them.
fn require_signature_verifier(config: &YamlConfig, has_verifier: bool) -> Result<(), InitError> {
    if config.patch_public_key.is_some() && !has_verifier {
        shorebird_error!("Patch public key configured but no signature verifier registered");
        return Err(InitError::NoSignatureVerifier);
    }
    Ok(())
}

/// Refuses to start with a `base_url` that isn't https: the patch check, events
/// and crash reports all go there. Like any bad config, this leaves the app on
/// its base release.
fn require_https_base_url(config: &YamlConfig) -> Result<(), InitError> {
    if crate::network::HTTP_ALLOWED {
        shorebird_warn!("Built with allow-http: plain http URLs are allowed");
    }
    match config
        .base_url
        .as_deref()
        .map(crate::network::require_https)
    {
        Some(Err(e)) => {
            shorebird_error!("{}", e);
            Err(InitError::InvalidArgument("base_url".to_string(), e.0))
        }
        _ => Ok(()),
    }
}

/// If, at initialization time, we detect that we were in the process of booting a patch, report a
/// failure to boot for that patch and queue an event to report the failure.
pub fn handle_prior_boot_failure_if_necessary() -> Result<(), InitError> {
    with_config(|config| {
        let (_lock, mut state) = load_state(config)?;
        if let Some(patch) = state.currently_booting_patch() {
            let boot_time_info = state
                .boot_started_at()
                .map(|ts| format!(",boot_started_at={ts}"))
                .unwrap_or_default();

            let file_info = match std::fs::metadata(&patch.path) {
                Ok(meta) => format!("file_ok=true,file_size={}", meta.len()),
                Err(_) => "file_ok=false,file_missing".to_string(),
            };

            let now = crate::time::unix_timestamp();
            let message = format!(
                "crash_recovery: patch {} failed to boot (detected_at={now}{boot_time_info},{file_info})",
                patch.number
            );

            state.record_boot_failure_for_patch(patch.number)?;
            state.queue_event(PatchEvent::new(
                config,
                EventType::PatchInstallFailure,
                patch.number,
                state.client_id(),
                Some(&message),
            ))?;
        }
        state.lifecycle().cleanup_unreferenced_patch_dirs();
        sync_crash_reporting(config, &mut state);

        Ok(())
    })
    .map_err(|e| {
        shorebird_error!("Failed to clean up after a failed patch: {:?}", e);
        InitError::FailedToCleanUpFailedPatch
    })
}

/// Harvests any `pending_crash.bin` left by a prior launch and arms crash
/// capture when enabled, or disarms and clears any pending crash report when
/// disabled. Returns true if a pending crash report is ready to upload.
fn sync_crash_reporting(config: &UpdateConfig, state: &mut UpdaterState) -> bool {
    if config.crash_reporting {
        if let Some(record) = crate::crash_reporting::take_pending_crash(&config.storage_dir) {
            if let Some(report) =
                crate::network::CreateCrashReportRequest::from_record(config, &record)
            {
                if !state.has_reported_crash(&report.dedup_hash) {
                    if let Err(err) = state.set_pending_crash_report(Some(report)) {
                        shorebird_warn!("Failed to persist pending crash report: {:?}", err);
                    }
                }
            }
        }
        crate::crash_reporting::arm(&config.storage_dir);
        state.pending_crash_report().is_some()
    } else {
        crate::crash_reporting::disarm(&config.storage_dir);
        if let Err(err) = state.set_pending_crash_report(None) {
            shorebird_warn!("Failed to clear pending crash report: {:?}", err);
        }
        false
    }
}

/// Whether the auto-update flag is set to true in the config.
pub fn should_auto_update() -> anyhow::Result<bool> {
    with_config(|config| Ok(config.auto_update))
}

/// Synchronously checks for an update on the first non-null channel of:
///   1. `c_channel`
///   2. The channel specified in shorebird.yaml
///   3. The default "stable" channel
///
/// Returns true if `update` would change the next-boot patch: a patch is
/// available for download, or an offered patch is already installed but
/// isn't next boot. Returns false if the offered patch is already next boot.
pub fn check_for_downloadable_update(channel: Option<&str>) -> anyhow::Result<bool> {
    let (client_id, current_patch_number) = with_state(|state| {
        Ok((
            state.client_id().to_string(),
            state.running_patch().map(|p| p.number),
        ))
    })?;

    let (request, url, request_fn) = with_config(|config| {
        let mut config = config.clone();

        if let Some(channel) = channel {
            config.channel = channel.to_string()
        }

        Ok((
            PatchCheckRequest::new(&config, &client_id, current_patch_number),
            patches_check_url(&config.base_url),
            config.network_hooks.patch_check_request_fn,
        ))
    })?;

    let response = request_fn(&url, request)?;
    shorebird_debug!("Patch check response: {:?}", response);

    if let Some(rolled_back_patches) = response.rolled_back_patch_numbers {
        roll_back_patches_if_needed(rolled_back_patches)?;
    }

    if let Some(patch) = response.patch {
        let Some(action) = with_state(|s| Ok(decide_patch_start(s.lifecycle(), &patch)))? else {
            return Ok(false);
        };
        // True means `update` would change what boots next, not only that
        // bytes are pending download. `Reselect` fetches nothing, but the
        // patch only becomes next boot once `update` runs, and callers that
        // see `false` here (the Dart package's `checkForUpdate`) don't run
        // it.
        Ok(matches!(
            action,
            DownloadAction::Fresh
                | DownloadAction::Resume { .. }
                | DownloadAction::Complete
                | DownloadAction::Reselect
        ))
    } else {
        Ok(false)
    }
}

fn decide_patch_start(
    lifecycle: &lifecycle::PatchLifecycle,
    patch: &Patch,
) -> Option<DownloadAction> {
    let (url, hash, sig) = match (&patch.download_url, &patch.hash, &patch.asset_manifest) {
        (Some(u), Some(h), _) => (u.as_str(), h.as_str(), patch.hash_signature.as_deref()),
        (None, None, Some(m)) => (
            m.manifest_url.as_str(),
            m.hash.as_str(),
            m.hash_signature.as_deref(),
        ),
        _ => return None,
    };
    // A non-https URL is a bad offer, refused before anything is downloaded.
    if let Some(e) = patch
        .urls()
        .find_map(|u| crate::network::require_https(u).err())
    {
        shorebird_error!("Patch {}: {}", patch.number, e);
        return None;
    }
    let action = lifecycle.decide_start(patch.number, url, hash, sig);
    if matches!(action, DownloadAction::Fresh) && patch.hash.is_some() {
        if let Some(m) = patch.asset_manifest.as_ref() {
            if matches!(
                lifecycle.decide_start(
                    patch.number,
                    &m.manifest_url,
                    &m.hash,
                    m.hash_signature.as_deref(),
                ),
                DownloadAction::Skip(SkipReason::KnownBad)
            ) {
                return Some(DownloadAction::Skip(SkipReason::KnownBad));
            }
        }
    }
    Some(action)
}

fn check_hash(path: &Path, expected_string: &str) -> anyhow::Result<()> {
    // Validate the expected string is a hex-encoded hash.
    if !expected_string.len().is_multiple_of(2)
        || !expected_string.bytes().all(|b| b.is_ascii_hexdigit())
    {
        anyhow::bail!("Invalid hash string from server.");
    }
    let hash = crate::cache::hash_file(path)
        .with_context(|| format!("Failed to hash file: {:?}", path))?;
    let hash_matches = hash == expected_string;
    // This is a common error for developers.  We could avoid it entirely
    // by sending the hash of `libapp.so` to the server and having the
    // server only send updates when the hash matches.
    // https://github.com/shorebirdtech/updater/issues/56
    if !hash_matches {
        // Tag as `CorruptPatch` (via context) so the failure classifier can
        // categorize it; the detailed, developer-facing message is preserved.
        return Err(UpdateError::CorruptPatch).context(format!(
            "Update rejected: hash mismatch. Update was downloaded but \
            contents did not match the expected hash. This is most often \
            caused by using the same version number with a different app \
            binary. Path: {path:?}, expected: {expected_string}, got: {hash}"
        ));
    }
    shorebird_debug!("Hash match: {:?}", path);
    Ok(())
}

impl ReadSeek for Cursor<Vec<u8>> {}
impl ReadSeek for fs::File {}

// FIXME: these patch_base functions should move to platform-specific modules where they can all be tested.
#[cfg(any(target_os = "android", test))]
fn patch_base(config: &UpdateConfig) -> anyhow::Result<Box<dyn ReadSeek>> {
    crate::android::open_base_lib(&config.libapp_path, "libapp.so")
}

// On Apple platforms the engine supplies the base: just the Dart snapshot
// regions of the app binary, which patches are diffed against. The rest of the
// binary (Mach-O headers, code signature) can change after release, e.g. when
// the app is re-signed for notarization or the Mac App Store.
#[cfg(all(not(test), target_os = "ios"))]
fn patch_base(config: &UpdateConfig) -> anyhow::Result<Box<dyn ReadSeek>> {
    config.file_provider.open()
}

#[cfg(all(not(test), target_os = "macos"))]
fn patch_base(config: &UpdateConfig) -> anyhow::Result<Box<dyn ReadSeek>> {
    macos_patch_base(config.file_provider.open(), &config.libapp_path)
}

/// macOS engines from before they served the Dart snapshot base fail to open
/// one, and the CLI diffs their patches against the whole App.framework/App,
/// so fall back to that file. Remove once every engine with this updater
/// serves the base.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_patch_base(
    engine_base: anyhow::Result<Box<dyn ReadSeek>>,
    libapp_path: &Path,
) -> anyhow::Result<Box<dyn ReadSeek>> {
    if let Ok(base) = engine_base {
        return Ok(base);
    }
    let file =
        fs::File::open(libapp_path).with_file_context(FileOperation::ReadFile, libapp_path)?;
    Ok(Box::new(file))
}

#[cfg(all(
    not(test),
    not(target_os = "ios"),
    not(target_os = "macos"),
    not(target_os = "android")
))]
fn patch_base(config: &UpdateConfig) -> anyhow::Result<Box<dyn ReadSeek>> {
    let file = fs::File::open(&config.libapp_path)
        .with_file_context(FileOperation::ReadFile, &config.libapp_path)?;
    Ok(Box::new(file))
}

fn copy_update_config() -> anyhow::Result<UpdateConfig> {
    with_config(|config: &UpdateConfig| Ok(config.clone()))
}

// Callers must possess the Updater lock, but we don't care about the contents
// since they're empty.
fn update_internal(_: &UpdaterLockState, channel: Option<&str>) -> anyhow::Result<UpdateStatus> {
    // Only one copy of Update can be running at a time.
    // Update will take the global Updater lock.
    // Update will need to take the Config lock at times, but will only
    // do so as long as is needed to read from the config and will not
    // hold the config lock across network requests.
    // Steps:
    // Checks Update lock, if held, return error, otherwise takes lock for
    // entire duration of update.
    // Loads state from disk (holds Config lock while reading).
    // Uses current update information to build request and send to server.
    // If update is not available, returns.
    // Update is available, so uses returned information to download update.
    // Downloads update to a temporary location.
    // Checks hash of downloaded file.
    // Takes Config lock and installs patch.
    // Saves state to disk (holds Config lock while writing).

    let mut config = copy_update_config()?;
    if let Some(channel) = channel {
        config.channel = channel.to_string();
    }

    // A flush already running (one started at launch) covers the queue;
    // don't hold up the patch check behind its network request.
    if let Ok(flush) = EVENT_FLUSH_LOCK.try_lock() {
        send_queued_events(&flush);
    }
    let request = with_state(|state| {
        Ok(PatchCheckRequest::new(
            &config,
            &state.client_id(),
            state.running_patch().map(|p| p.number),
        ))
    })?;

    // Check for update.
    let patch_check_request_fn = &(config.network_hooks.patch_check_request_fn);
    let response = patch_check_request_fn(&patches_check_url(&config.base_url), request)?;
    shorebird_info!("Patch check response: {:?}", response);

    if let Some(rolled_back_patches) = response.rolled_back_patch_numbers {
        roll_back_patches_if_needed(rolled_back_patches)?;
    }

    if !response.patch_available {
        return Ok(UpdateStatus::NoUpdate);
    }

    let patch = response.patch.ok_or(UpdateError::BadServerResponse)?;
    let action = with_state(|s| Ok(decide_patch_start(s.lifecycle(), &patch)))?
        .ok_or(UpdateError::BadServerResponse)?;
    match action {
        DownloadAction::Skip(SkipReason::KnownBad) => {
            shorebird_info!("Patch {} is known bad, skipping.", patch.number);
            return Ok(UpdateStatus::UpdateIsBadPatch);
        }
        DownloadAction::Skip(SkipReason::AlreadyInstalled) => {
            shorebird_info!("Patch {} is already installed, skipping.", patch.number);
            return Ok(UpdateStatus::NoUpdate);
        }
        _ => {}
    }

    let patch_number = patch.number;
    let result = if action == DownloadAction::Reselect {
        reselect_installed_patch(&config, &patch)
    } else {
        download_and_install_patch(&config, &patch, action)
    };

    if let Err(ref err) = result {
        // Queue a diagnostic event for the failed update attempt.
        // This captures download failures, inflate errors, hash mismatches,
        // and install failures — all of which are otherwise invisible.
        // The category is sent as a structured field (not baked into the
        // message string) so the server can consume it directly; it is derived
        // here rather than over the FFI, so we get categorized failure
        // reporting with no C ABI change.
        let queue_result = with_mut_state(|state| {
            state.queue_event(update_failure_event(
                &config,
                state.client_id(),
                "update_failure",
                patch_number,
                err,
            ))
        });
        if let Err(queue_err) = queue_result {
            shorebird_error!("Failed to queue update failure event: {:?}", queue_err);
        }
    }

    result
}

/// The most queued events one flush sends, so a backlog doesn't hold up the
/// patch check that follows it in `update()`; the rest go on later flushes.
const MAX_EVENTS_PER_FLUSH: usize = 3;

/// Held while a flush runs, so two flushes (the update thread and one after
/// a launch) don't send the same queued event twice.
static EVENT_FLUSH_LOCK: Mutex<()> = Mutex::new(());

/// Flushes started by [`spawn_event_flush`] that may still be running. Tests
/// wait on them so a flush can't reach into the next test's state.
#[cfg(any(test, feature = "test-hooks"))]
static EVENT_FLUSH_THREADS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Sends queued events, oldest first, removing each once the server answers
/// 2xx. Stops at the first event the server couldn't take (offline, 5xx,
/// most 4xx), leaving it and the rest queued for the next flush. An event the
/// server refuses (see [`is_refused_event`]) is dropped: sending it again
/// gets the same answer, and keeping it would block every event behind it.
///
/// Must not be called with the config lock held: it takes it to read and
/// write the queue, and releases it while sending.
fn flush_queued_events() {
    let flush = EVENT_FLUSH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    send_queued_events(&flush);
}

/// The body of [`flush_queued_events`], for a caller already holding
/// [`EVENT_FLUSH_LOCK`].
fn send_queued_events(_flush: &std::sync::MutexGuard<'_, ()>) {
    let Ok(config) = copy_update_config() else {
        return;
    };
    flush_pending_crash_report(&config);
    let events = match with_state(|state| Ok(state.copy_events(MAX_EVENTS_PER_FLUSH))) {
        Ok(events) => events,
        Err(err) => {
            shorebird_error!("Failed to read queued events: {:?}", err);
            return;
        }
    };
    for event in events {
        match crate::network::send_patch_event(event.clone(), &config) {
            Ok(()) => {}
            Err(err) if is_refused_event(&err) => {
                shorebird_error!("Server refused event, dropping it: {:?}", err);
            }
            Err(err) => {
                shorebird_error!("Failed to report event, will retry: {:?}", err);
                return;
            }
        }
        if let Err(err) = with_mut_state(|state| state.remove_event(&event)) {
            shorebird_error!("Failed to remove sent event: {:?}", err);
            return;
        }
    }
}

/// Uploads the persisted pending crash report once when crash reporting is
/// enabled, recording its dedup hash on 2xx or dropping it if the server
/// refuses the payload (400/413/422). Transient failures leave it for retry.
fn flush_pending_crash_report(config: &UpdateConfig) {
    if !config.crash_reporting {
        return;
    }
    let pending = match with_state(|state| Ok(state.pending_crash_report().cloned())) {
        Ok(Some(report)) => report,
        Ok(None) => return,
        Err(err) => {
            shorebird_error!("Failed to read pending crash report: {:?}", err);
            return;
        }
    };

    match crate::network::send_crash_report(pending.clone(), config) {
        Ok(()) => {
            if let Err(err) =
                with_mut_state(|state| state.mark_crash_report_sent(&pending.dedup_hash))
            {
                shorebird_error!("Failed to record sent crash report: {:?}", err);
            }
        }
        Err(err) if is_refused_event(&err) => {
            shorebird_error!("Server refused crash report, dropping it: {:?}", err);
            if let Err(clear_err) = with_mut_state(|state| state.set_pending_crash_report(None)) {
                shorebird_error!("Failed to clear refused crash report: {:?}", clear_err);
            }
        }
        Err(err) => {
            shorebird_error!("Failed to upload crash report, will retry: {:?}", err);
        }
    }
}

/// True when the server refused the event itself (400, 413, 422), so sending
/// it again gets the same answer. Other 4xx (401, 403, 404, 407) usually come
/// from a proxy or a server deployed wrong rather than the event, so the event
/// is kept.
fn is_refused_event(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<crate::network::NetworkError>(),
            Some(crate::network::NetworkError::Server {
                status: 400 | 413 | 422,
                ..
            })
        )
    })
}

/// Runs [`flush_queued_events`] on its own thread, so the caller doesn't wait
/// on the network. Unit tests run it inline instead, so what a test reads
/// from the queue never depends on how far a flush thread has got.
fn spawn_event_flush() {
    if cfg!(test) {
        flush_queued_events();
        return;
    }
    // Builder rather than thread::spawn, which panics (aborting the app)
    // when the OS won't make a thread.
    let handle = match std::thread::Builder::new().spawn(flush_queued_events) {
        Ok(handle) => handle,
        Err(err) => {
            shorebird_error!("Failed to start event flush: {:?}", err);
            return;
        }
    };
    #[cfg(not(any(test, feature = "test-hooks")))]
    drop(handle);
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let mut threads = EVENT_FLUSH_THREADS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        threads.retain(|thread| !thread.is_finished());
        threads.push(handle);
    }
}

/// Queues `event` for the next flush. If the queue can't be saved (a full
/// disk), sends `event` once on its own thread instead, as the updater did
/// before it queued installs and downloads, rather than losing it.
fn queue_or_send_event(state: &mut UpdaterState, config: &UpdateConfig, event: PatchEvent) {
    if let Err(err) = state.queue_event(event.clone()) {
        shorebird_error!("Failed to queue event, sending it once: {:?}", err);
        let config = config.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            if let Err(err) = crate::network::send_patch_event(event, &config) {
                shorebird_error!("Failed to report event: {:?}", err);
            }
        });
        if let Err(err) = spawned {
            shorebird_error!("Failed to start event send: {:?}", err);
        }
    }
}

/// Waits for every flush [`spawn_event_flush`] started.
#[cfg(any(test, feature = "test-hooks"))]
pub fn testing_wait_for_event_flushes() {
    let threads: Vec<_> = EVENT_FLUSH_THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect();
    for thread in threads {
        let _ = thread.join();
    }
}

/// A `PatchUpdateFailure` event for `err`, its message prefixed with
/// `context` (`update_failure`, `boot_validation`) and its category from
/// [`classify_failure`].
fn update_failure_event(
    config: &UpdateConfig,
    client_id: String,
    context: &str,
    patch_number: usize,
    err: &anyhow::Error,
) -> PatchEvent {
    let message = format!(
        "{context}: patch {patch_number} failed ({})",
        event_error_message(err, config)
    );
    let mut event = PatchEvent::new(
        config,
        EventType::PatchUpdateFailure,
        patch_number,
        client_id,
        Some(&message),
    );
    event.failure_category = Some(classify_failure(err).code().to_string());
    event
}

/// Formats an error for an event's message: root cause first (see
/// [`root_cause_first`]), paths under the updater's own directories made
/// relative to them, then truncated.
fn event_error_message(err: &anyhow::Error, config: &UpdateConfig) -> String {
    truncate_error_message(&relativize_paths(&root_cause_first(err), config))
}

/// Formats an error chain with its cause first, then the contexts around it
/// from the outermost in, so `a: b: cause` reads `cause; a: b`.
///
/// `{:#}` puts the cause last, where truncation cuts it: an inflate failure's
/// context carries ~180 bytes of byte counters plus the output path, so the
/// base or patch read error that explains it never reached the server.
///
/// The cause is the innermost error that isn't an [`UpdateError`] tag:
/// `Err(UpdateError::CorruptPatch).context(detail)` leads with `detail`, as
/// the tag is already sent as the event's `failure_category`. A context that
/// ends by repeating the cause (as `with_file_context` does) drops the repeat.
/// A single-error chain is unchanged.
fn root_cause_first(err: &anyhow::Error) -> String {
    let errors: Vec<&(dyn std::error::Error + 'static)> = err.chain().collect();
    let Some(cause_index) = errors
        .iter()
        .rposition(|e| e.downcast_ref::<UpdateError>().is_none())
    else {
        return format!("{:#}", err);
    };
    let cause = errors[cause_index].to_string();
    let rest: Vec<String> = errors
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != cause_index)
        .map(|(_, e)| {
            let text = e.to_string();
            match text.strip_suffix(&format!(": {cause}")) {
                Some(stripped) => stripped.to_string(),
                None => text,
            }
        })
        .collect();
    if rest.is_empty() {
        return cause;
    }
    format!("{cause}; {}", rest.join(": "))
}

/// Replaces the absolute directories the updater works in with placeholders,
/// so `/var/mobile/Containers/Data/Application/<uuid>/Library/.../patches/1`
/// is reported as `<storage>/patches/1`. Those prefixes carry the Windows
/// user name and the iOS container id, which are identifying and say nothing
/// about why the update failed.
fn relativize_paths(msg: &str, config: &UpdateConfig) -> String {
    let mut roots: Vec<(&Path, &str)> = vec![(config.storage_dir.as_path(), "<storage>")];
    if let Some(code_cache_dir) = config.download_dir.parent() {
        roots.push((code_cache_dir, "<code_cache>"));
    }
    // On Android `libapp_path` is already the APK directory (see
    // `libapp_path_from_settings`); elsewhere it is the libapp file.
    let app_dir = if cfg!(target_os = "android") {
        Some(config.libapp_path.as_path())
    } else {
        config.libapp_path.parent()
    };
    if let Some(app_dir) = app_dir {
        roots.push((app_dir, "<app>"));
    }
    // Longest first, so a directory nested in another is replaced whole.
    roots.sort_by_key(|(root, _)| std::cmp::Reverse(root.as_os_str().len()));

    let mut msg = msg.to_string();
    for (root, placeholder) in roots {
        // A filesystem root prefixes everything, and a relative path (".")
        // can match text that isn't a path at all.
        if !root.is_absolute() || root.parent().is_none() {
            continue;
        }
        // Paths reach messages both through Display and through Debug, which
        // escapes (e.g. Windows backslashes become `\\`).
        let displayed = root.display().to_string();
        let debugged = format!("{:?}", root);
        let debugged = debugged
            .strip_prefix('"')
            .and_then(|d| d.strip_suffix('"'))
            .unwrap_or(&debugged);
        msg = msg.replace(&displayed, placeholder);
        if debugged != displayed {
            msg = msg.replace(debugged, placeholder);
        }
    }
    msg
}

/// Truncates an error message to a reasonable length for the event payload.
/// Avoids sending excessively long messages while preserving the root cause.
fn truncate_error_message(msg: &str) -> String {
    const MAX_LEN: usize = 256;
    if msg.len() <= MAX_LEN {
        return msg.to_string();
    }
    // Cut on a char boundary: slicing inside a multi-byte character panics.
    let mut end = MAX_LEN - 3;
    while !msg.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &msg[..end])
}

fn verify_sig(config: &UpdateConfig, n: usize, hash: &str, sig: Option<&str>) -> Result<()> {
    let Err(e) = crate::cache::check_patch_signature(hash, sig, config.patch_public_key.as_deref())
    else {
        return Ok(());
    };
    let _ = with_mut_state(|s| s.lifecycle_mut().record_signature_refused(n, hash, sig));
    Err(e.context(UpdateError::InvalidSignature))
}

fn download_verified(hooks: &NetworkHooks, url: &str, dest: &Path, hash: &str) -> Result<()> {
    let dl = download_to_path(hooks, url, dest, None, &mut |_| Ok(()))?;
    if dl.content_length.is_some_and(|exp| dl.total_bytes != exp) {
        return Err(UpdateError::BadServerResponse).context("Download size mismatch");
    }
    check_hash(dest, hash)
}

fn download_and_install_patch(
    config: &UpdateConfig,
    patch: &crate::network::Patch,
    action: DownloadAction,
) -> anyhow::Result<UpdateStatus> {
    if let Some(h) = patch.hash.as_deref() {
        verify_sig(config, patch.number, h, patch.hash_signature.as_deref())?;
    }
    if let Some(m) = patch.asset_manifest.as_ref() {
        verify_sig(config, patch.number, &m.hash, m.hash_signature.as_deref())?;
    }

    // Another process (the updater lock is per process) may have installed
    // this patch since this one decided to fetch it. Stop before touching
    // its files or its state.
    if already_installed(patch) {
        return Ok(UpdateStatus::UpdateInstalled);
    }

    shorebird_info!(
        "Downloading patch {} for app {} (version {})",
        patch.number,
        config.app_id,
        config.release_version
    );

    let Some((download_url, hash)) = patch.download_url.as_deref().zip(patch.hash.as_deref())
    else {
        let manifest_ref = patch
            .asset_manifest
            .as_ref()
            .ok_or(UpdateError::BadServerResponse)?;
        install_patch_assets(config, patch.number, manifest_ref, false)?;
        return finalize_installed_patch(config, patch.number, None);
    };

    let download_path =
        lifecycle::download_artifact_path(Path::new(&config.download_dir), patch.number);

    let resume = match action {
        DownloadAction::Complete => {
            // Every byte is on disk already: a prior attempt finished the
            // download, whether or not it got to record that.
            shorebird_info!("Prior download already complete; skipping fetch.");
            let size = std::fs::metadata(&download_path)
                .with_file_context(FileOperation::GetMetadata, &download_path)?
                .len();
            with_mut_state(|state| {
                state
                    .lifecycle_mut()
                    .record_download_complete(patch.number, size)
            })?;
            None
        }
        DownloadAction::Resume { offset, validator } => {
            shorebird_info!("Resuming download from byte {}", offset);
            Some(Some(crate::network::Resume { offset, validator }))
        }
        _ => {
            // A fresh start never trusts bytes left on disk: remove them
            // before the request, so one that fails before any response
            // can't leave an old file to resume past its end.
            if let Err(e) = std::fs::remove_file(&download_path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e).with_file_context(FileOperation::DeleteFile, &download_path);
                }
            }
            crate::crash_point::crash_point("stale download removed");
            // Record `Downloading` *before* the network call so we can detect
            // partial files on the next attempt and resume. Checked in the
            // same state write, so another process's install that finished
            // since the check above isn't overwritten.
            let installed = with_mut_state(|state| {
                if installed_under(state, patch) {
                    return Ok(true);
                }
                state.lifecycle_mut().record_download_started(
                    patch.number,
                    download_url,
                    hash,
                    patch.hash_signature.as_deref(),
                )?;
                Ok(false)
            })?;
            if installed {
                return Ok(UpdateStatus::UpdateInstalled);
            }
            Some(None)
        }
    };

    if let Some(resume) = resume {
        if let Some(parent) = download_path.parent() {
            std::fs::create_dir_all(parent).with_file_context(FileOperation::CreateDir, parent)?;
        }

        // Consider supporting allowing the system to download for us (e.g. iOS).
        let dl_result = download_to_path(
            &config.network_hooks,
            download_url,
            &download_path,
            resume.as_ref(),
            &mut |response| {
                with_mut_state(|state| {
                    state.lifecycle_mut().record_download_response(
                        patch.number,
                        response.expected_size,
                        response.validator.as_deref(),
                    )
                })
            },
        )?;

        // Server-side bug check: when the server told us the object's size
        // ahead of time but delivered a different number of bytes,
        // surface the contract violation directly instead of letting it
        // surface obliquely through inflate failure.
        if let Some(expected) = dl_result.content_length {
            if dl_result.total_bytes != expected {
                let _ = with_mut_state(|state| state.uninstall_patch(patch.number));
                // Server declared a size it did not deliver: a server
                // contract violation, tagged so the classifier reports `Server`.
                return Err(UpdateError::BadServerResponse).context(format!(
                    "Download size mismatch: expected {expected} bytes, got {}",
                    dl_result.total_bytes
                ));
            }
        }

        // Transition to `Downloaded`. The recorded size is the actual
        // on-disk byte count.
        with_mut_state(|state| {
            state
                .lifecycle_mut()
                .record_download_complete(patch.number, dl_result.total_bytes)
        })?;
    }

    if already_installed(patch) {
        return Ok(UpdateStatus::UpdateInstalled);
    }
    match install_downloaded_patch(
        config,
        patch.number,
        hash,
        &download_path,
        patch.asset_manifest.as_ref(),
    ) {
        // Another process installed the patch while this one did; its
        // install stands.
        Err(_) if already_installed(patch) => Ok(UpdateStatus::UpdateInstalled),
        result => result,
    }
}

/// Whether `patch` is already `Installed` under the offer's signature.
fn already_installed(patch: &crate::network::Patch) -> bool {
    with_state(|state| Ok(installed_under(state, patch))).unwrap_or(false)
}

/// `Installed` records no hash, so the signature is what's compared: in the
/// unsigned case another offer of the same patch number matches too. Only
/// a race reaches this; `decide_start` reselects an `Installed` patch first.
fn installed_under(state: &UpdaterState, patch: &crate::network::Patch) -> bool {
    matches!(
        state.lifecycle().read_state(patch.number),
        Some(lifecycle::PatchState::Installed { signature, .. })
            if signature == patch.hash_signature
    )
}

/// Makes an already-installed patch the next-boot patch again, without
/// fetching it. This is the path for a device that moved to a different
/// patch (say, by switching to a track whose latest patch is lower) and is
/// now offered this one again.
///
/// The offer gets the same checks a download does, against the bytes
/// already on disk: its signature must verify, and the installed artifact
/// must hash to the offered hash.
///
/// A refused signature returns an error and changes no state: unlike the
/// download path, nothing is tombstoned, because the installed bytes were
/// accepted under an earlier offer and may be the patch the app is running.
///
/// Installed bytes that don't hash to the offer or can't be read (corrupted
/// or missing on disk, or a patch number re-uploaded with different
/// contents) are replaced by a fresh download, unless they are the running
/// patch, whose file is in use; then this returns an error and changes
/// nothing.
///
/// Bad patches never get here: `decide_start` skips them. No
/// `PatchDownload` event is sent when nothing is downloaded.
fn reselect_installed_patch(
    config: &UpdateConfig,
    patch: &crate::network::Patch,
) -> anyhow::Result<UpdateStatus> {
    // The offer's code hash and asset manifest hash each name bytes we
    // already hold, so each gets the signature check a download would.
    let offered: Vec<(&str, Option<&str>)> = patch
        .hash
        .as_deref()
        .map(|h| (h, patch.hash_signature.as_deref()))
        .into_iter()
        .chain(
            patch
                .asset_manifest
                .as_ref()
                .map(|m| (m.hash.as_str(), m.hash_signature.as_deref())),
        )
        .collect();
    for (hash, signature) in &offered {
        crate::cache::check_patch_signature(hash, *signature, config.patch_public_key.as_deref())
            .context(UpdateError::InvalidSignature)?;
    }

    // The installed code artifact must hash to the offered code hash, and
    // the installed asset manifest (downloaded verified against the offered
    // manifest hash) to the offered manifest hash; a part the offer lacks
    // must be absent on disk. An unreadable file is treated like one that
    // doesn't match. The manifest lists each asset's hash, and boot checks
    // each asset's size against it, as for any installed patch.
    let storage_dir = Path::new(&config.storage_dir);
    let matches_part = |path: PathBuf, offered_hash: Option<&str>| match offered_hash {
        None => !path.exists(),
        Some(expected) => match crate::cache::hash_file(&path) {
            Ok(actual) => actual == expected,
            Err(e) => {
                shorebird_error!("Failed to hash installed {}: {:?}", path.display(), e);
                false
            }
        },
    };
    let matches_offer = matches_part(
        lifecycle::installed_artifact_path(storage_dir, patch.number),
        patch.hash.as_deref(),
    ) && matches_part(
        manifest_path(&lifecycle::installed_assets_dir(storage_dir, patch.number)),
        patch.asset_manifest.as_ref().map(|m| m.hash.as_str()),
    );
    if !matches_offer {
        // One lock for the check and the uninstall, so no engine can start
        // running the patch in between.
        with_mut_state(|state| {
            if state.running_patch().map(|p| p.number) == Some(patch.number) {
                anyhow::bail!(
                    "Installed patch {} does not match the offered patch or could not be \
                    read, and it is the running patch, so it was left in place.",
                    patch.number
                );
            }
            shorebird_info!(
                "Installed patch {} does not match the offered patch; downloading it again.",
                patch.number
            );
            state.uninstall_patch(patch.number)
        })?;
        return download_and_install_patch(config, patch, DownloadAction::Fresh);
    }

    // As after a download, the patch this process loaded stays installed
    // even while no boot breadcrumb names it.
    let running_patch = crate::config::running_patch_number();
    with_mut_state(|state| {
        state
            .lifecycle_mut()
            .promote_to_next_boot(patch.number, running_patch)
    })?;
    shorebird_info!(
        "Patch {} is already installed. It will be launched when the app next restarts.",
        patch.number
    );
    Ok(UpdateStatus::UpdateInstalled)
}

/// Inflates the compressed bytes at `download_path` into the lifecycle's
/// installed location, hash-checks the result, and transitions the patch
/// from `Downloaded` to `Installed`. Marks the patch `Bad` (with the
/// appropriate reason) on inflate or hash-check failure so the next
/// update cycle short-circuits via `decide_start`.
fn install_downloaded_patch(
    config: &UpdateConfig,
    patch_number: usize,
    hash: &str,
    download_path: &Path,
    asset_manifest: Option<&PatchAssetManifestRef>,
) -> anyhow::Result<UpdateStatus> {
    let installed_path =
        lifecycle::installed_artifact_path(Path::new(&config.storage_dir), patch_number);

    // Another process (the updater lock is per process) may be installing
    // the same patch. Inflate into a file only this install writes, check
    // that file, and only then move it into place: a concurrent writer of
    // `dlc.vmcode` can't make this process see a hash mismatch and
    // tombstone a good patch, and readers never see a half-written file.
    let staging = staging_sibling(&installed_path, "tmp");
    let result = inflate_and_check(config, patch_number, hash, download_path, &staging);
    if result.is_err() {
        let _ = fs::remove_file(&staging);
    }
    result?;
    if let Err(e) = fs::rename(&staging, &installed_path) {
        let _ = fs::remove_file(&staging);
        return Err(e).with_file_context(FileOperation::RenameFile, &installed_path);
    }
    crate::crash_point::crash_point("installed patch renamed into place");
    // Staging files of other installs of this patch: one killed mid-inflate,
    // or one still running, whose rename now fails harmlessly.
    remove_staging_siblings(&installed_path, "tmp");

    let installed_size = std::fs::metadata(&installed_path)?.len();
    if let Some(manifest_ref) = asset_manifest {
        install_patch_assets(config, patch_number, manifest_ref, true)?;
    }
    finalize_installed_patch(config, patch_number, Some(installed_size))
}

/// A path beside `path` that only this call uses:
/// `<name>.<pid>-<nonce>.<suffix>`.
fn staging_sibling(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(
        "{name}.{}-{}.{suffix}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ))
}

/// Removes every [`staging_sibling`] of `path` with `suffix`, file or
/// directory, whose process has exited (one killed mid-install). A live
/// process's staging is left alone: removing it would fail that install.
/// Best effort.
fn remove_staging_siblings(path: &Path, suffix: &str) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let prefix = format!("{}.", name.to_string_lossy());
    let end = format!(".{suffix}");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if entry_name.starts_with(&prefix) && entry_name.ends_with(&end) {
            let pid = entry_name[prefix.len()..]
                .split('-')
                .next()
                .and_then(|p| p.parse::<u32>().ok());
            if pid.is_some_and(process_may_be_running) {
                continue;
            }
            let p = entry.path();
            let _ = if p.is_dir() {
                fs::remove_dir_all(&p)
            } else {
                fs::remove_file(&p)
            };
        }
    }
}

/// Whether process `pid` may still be running. This process counts as
/// running: its own staging belongs to an install still in progress.
#[cfg(unix)]
fn process_may_be_running(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Signal 0 checks for the process without signalling it. EPERM means it
    // exists under another user.
    // SAFETY: kill with signal 0 has no effect on the target.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    alive || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Elsewhere (Windows) a file or directory another process has open can't
/// be removed or renamed, so removing a live install's staging fails
/// harmlessly; only this process's own staging is skipped.
#[cfg(not(unix))]
fn process_may_be_running(pid: u32) -> bool {
    pid == std::process::id()
}

/// Inflates `download_path` into `output_path` and checks the result's hash,
/// tombstoning the patch only when its bytes are bad.
fn inflate_and_check(
    config: &UpdateConfig,
    patch_number: usize,
    hash: &str,
    download_path: &Path,
    output_path: &Path,
) -> anyhow::Result<()> {
    let patch_base_rs = patch_base(config)?;
    let inflated = inflate(download_path, patch_base_rs, output_path);
    crate::crash_point::crash_point("patch inflated");
    if let Err(e) = inflated {
        // Only bytes that won't decompress are evidence against the patch:
        // `inflate` tags those `CorruptPatch`. Any other failure is this
        // device's (disk full, permissions, the download removed by another
        // process that installed this patch first), so the patch isn't
        // tombstoned and a later attempt tries again. The error is returned
        // as-is, so its cause still classifies.
        if e.downcast_ref::<UpdateError>() == Some(&UpdateError::CorruptPatch) {
            mark_patch_bad(patch_number, BadReason::InvalidPatchBytes);
        }
        return Err(e);
    }
    #[cfg(test)]
    tests_install_race::between_inflate_and_check();

    if let Err(e) = check_hash(output_path, hash).with_context(|| {
        format!(
            "This app reports version {}, but the binary is different from \
        the version {} that was submitted to Shorebird.",
            config.release_version, config.release_version
        )
    }) {
        // Hash mismatch — bytes decompressed but produced the wrong
        // result. Most often a customer build/release mismatch on their
        // side; deterministic on this device. A file that couldn't be read
        // (another process's install removed it, say) is no evidence
        // against the patch.
        if !e.chain().any(|c| c.is::<std::io::Error>()) {
            mark_patch_bad(patch_number, BadReason::InstallHashMismatch);
        }
        return Err(e);
    }
    Ok(())
}

/// Lets a test run another process's step at an exact point of install.
#[cfg(test)]
pub(crate) mod tests_install_race {
    use std::cell::RefCell;

    thread_local! {
        static BETWEEN_INFLATE_AND_CHECK: RefCell<Option<Box<dyn FnMut()>>> =
            const { RefCell::new(None) };
    }

    pub fn set_between_inflate_and_check(step: Option<Box<dyn FnMut()>>) {
        BETWEEN_INFLATE_AND_CHECK.with(|s| *s.borrow_mut() = step);
    }

    thread_local! {
        static BEFORE_ASSETS_SWAP: RefCell<Option<Box<dyn FnMut()>>> =
            const { RefCell::new(None) };
    }

    pub fn set_before_assets_swap(step: Option<Box<dyn FnMut()>>) {
        BEFORE_ASSETS_SWAP.with(|s| *s.borrow_mut() = step);
    }

    pub(super) fn before_assets_swap() {
        // Taken out while it runs, so a step that installs again doesn't
        // run itself.
        let step = BEFORE_ASSETS_SWAP.with(|s| s.borrow_mut().take());
        if let Some(mut step) = step {
            step();
            BEFORE_ASSETS_SWAP.with(|s| *s.borrow_mut() = Some(step));
        }
    }

    pub(super) fn between_inflate_and_check() {
        // Taken out while it runs, like `before_assets_swap`.
        let step = BETWEEN_INFLATE_AND_CHECK.with(|s| s.borrow_mut().take());
        if let Some(mut step) = step {
            step();
            BETWEEN_INFLATE_AND_CHECK.with(|s| *s.borrow_mut() = Some(step));
        }
    }
}

fn finalize_installed_patch(
    config: &UpdateConfig,
    patch_number: usize,
    installed_code_size: Option<u64>,
) -> anyhow::Result<UpdateStatus> {
    with_mut_state(|state| {
        let lc = state.lifecycle_mut();
        match installed_code_size {
            Some(size) => lc.record_install_complete(patch_number, size)?,
            None => lc.record_asset_only_install_complete(patch_number)?,
        }
        // The patch this process loaded stays installed even while no boot
        // breadcrumb names it (an engine built and not yet run).
        let running_patch = crate::config::running_patch_number();
        state
            .lifecycle_mut()
            .promote_to_next_boot(patch_number, running_patch)?;
        shorebird_info!(
            "Patch {} successfully downloaded. It will be launched when the app next restarts.",
            patch_number
        );

        let event = PatchEvent::new(
            config,
            EventType::PatchDownload,
            patch_number,
            state.client_id(),
            None,
        );
        queue_or_send_event(state, config, event);
        Ok(())
    })?;
    spawn_event_flush();
    Ok(UpdateStatus::UpdateInstalled)
}

fn install_patch_assets(
    config: &UpdateConfig,
    n: usize,
    manifest_ref: &PatchAssetManifestRef,
    has_code: bool,
) -> Result<()> {
    let final_dir = lifecycle::installed_assets_dir(&config.storage_dir, n);
    // Only this install writes its staging directory, so another process
    // installing the same patch can't delete or write into it.
    let staging = staging_sibling(&final_dir, "staging");
    let res = (|| -> Result<()> {
        let path = manifest_path(&staging);
        download_verified(
            &config.network_hooks,
            &manifest_ref.manifest_url,
            &path,
            &manifest_ref.hash,
        )?;
        let bytes = fs::read(&path).with_file_context(FileOperation::ReadFile, &path)?;
        let manifest = PatchAssetManifest::parse(&bytes)?;
        if !has_code && manifest.assets.is_empty() {
            return Err(UpdateError::CorruptPatch).context("Asset-only manifest has no assets");
        }
        let mut local = collect_local_asset_blobs(&config.storage_dir, n);
        let files_dir = asset_files_path(&staging);
        fs::create_dir_all(&files_dir).with_file_context(FileOperation::CreateDir, &files_dir)?;
        for (key, entry) in &manifest.assets {
            let dest = asset_path_for_key(&files_dir, key)?;
            if let Some(p) = dest.parent() {
                fs::create_dir_all(p).with_file_context(FileOperation::CreateDir, p)?;
            }
            let reused = local.get(&entry.hash).into_iter().flatten().find(|c| {
                fs::metadata(c).is_ok_and(|m| m.is_file() && m.len() == entry.size)
                    && crate::cache::hash_file(c).is_ok_and(|h| h == entry.hash)
            });
            if let Some(src) = reused {
                fs::copy(src, &dest).with_file_context(FileOperation::WriteFile, &dest)?;
            } else {
                let url = blob_url(&manifest_ref.blob_base_url, &entry.hash);
                download_verified(&config.network_hooks, &url, &dest, &entry.hash)?;
                let meta = fs::metadata(&dest).with_file_context(FileOperation::GetMetadata, &dest);
                if meta?.len() != entry.size {
                    return Err(UpdateError::CorruptPatch).context(format!("Asset {key:?} size"));
                }
            }
            local.entry(entry.hash.clone()).or_default().push(dest);
        }
        #[cfg(test)]
        tests_install_race::before_assets_swap();
        swap_in_assets(&staging, &final_dir, &manifest_ref.hash)
    })();
    if let Err(ref err) = res {
        let _ = fs::remove_dir_all(&staging);
        if err.downcast_ref::<UpdateError>() == Some(&UpdateError::CorruptPatch) {
            mark_patch_bad(n, BadReason::InstallHashMismatch);
        }
    }
    res
}

/// Moves `staging` to `final_dir`, replacing what is there. If another
/// process put the same manifest there first, that install stands.
fn swap_in_assets(staging: &Path, final_dir: &Path, manifest_hash: &str) -> Result<()> {
    let installed_same =
        || crate::cache::hash_file(manifest_path(final_dir)).is_ok_and(|h| h == manifest_hash);
    let done = || {
        remove_staging_siblings(final_dir, "staging");
        remove_staging_siblings(final_dir, "old");
        // The staging name before per-install staging.
        let _ = fs::remove_dir_all(final_dir.with_file_name("assets.staging"));
        Ok(())
    };
    // Another process already put these assets in place.
    if installed_same() {
        let _ = fs::remove_dir_all(staging);
        return done();
    }
    // Each rename is atomic; between them `final_dir` is briefly absent.
    let aside = staging_sibling(final_dir, "old");
    match fs::rename(final_dir, &aside) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_file_context(FileOperation::RenameFile, final_dir),
    }
    crate::crash_point::crash_point("installed assets moved aside");
    let renamed = fs::rename(staging, final_dir);
    crate::crash_point::crash_point("staged assets renamed into place");
    match renamed {
        Ok(()) => {
            let _ = fs::remove_dir_all(&aside);
            done()
        }
        Err(e) => {
            // Put back what was there. If another process's install of the
            // same assets got there first (or was what was moved aside), it
            // stands.
            let _ = fs::remove_dir_all(staging);
            let _ = fs::rename(&aside, final_dir);
            if installed_same() {
                return done();
            }
            Err(e).with_file_context(FileOperation::RenameFile, final_dir)
        }
    }
}

fn collect_local_asset_blobs(
    storage_dir: &Path,
    exclude: usize,
) -> std::collections::HashMap<String, Vec<PathBuf>> {
    let mut blobs: std::collections::HashMap<String, Vec<PathBuf>> = Default::default();
    let Ok(entries) = fs::read_dir(storage_dir.join("patches")) else {
        return blobs;
    };
    for e in entries.flatten() {
        let Ok(num) = e.file_name().to_string_lossy().parse::<usize>() else {
            continue;
        };
        let dir = lifecycle::installed_assets_dir(storage_dir, num);
        let m = (num != exclude)
            .then(|| fs::read(manifest_path(&dir)).ok())
            .flatten()
            .and_then(|b| PatchAssetManifest::parse(&b).ok());
        for (k, a) in m.into_iter().flat_map(|m| m.assets) {
            if let Some(p) = asset_path_for_key(&asset_files_path(&dir), &k)
                .ok()
                .filter(|p| p.is_file())
            {
                blobs.entry(a.hash).or_default().push(p);
            }
        }
    }
    blobs
}

/// Marks `patch_number` Bad{reason} and recomputes `next_boot_patch`.
/// Errors are logged but not propagated — the caller is already
/// returning the underlying install error and the state-machine
/// bookkeeping is best-effort relative to that.
fn mark_patch_bad(patch_number: usize, reason: BadReason) {
    let result = with_mut_state(|state| {
        state.lifecycle_mut().mark_bad(patch_number, reason)?;
        state.lifecycle_mut().recompute_next_boot()
    });
    if let Err(e) = result {
        shorebird_error!(
            "Failed to mark patch {} bad after install failure: {:?}",
            patch_number,
            e
        );
    }
}

fn roll_back_patches_if_needed(patch_numbers: Vec<usize>) -> anyhow::Result<()> {
    with_mut_state(|state| {
        for patch_number in patch_numbers {
            state.uninstall_patch(patch_number)?;
        }
        Ok(())
    })
}

/// Synchronously checks for an update and downloads and installs it if available.
pub fn update(channel: Option<&str>) -> anyhow::Result<UpdateStatus> {
    match with_updater_thread_lock(|lock_state| update_internal(lock_state, channel)) {
        Ok(status) => Ok(status),
        Err(e) => {
            // "Another update is already running" is a benign outcome — the
            // in-progress update (typically the automatic updater thread) will
            // continue on its own. Surface it as a non-error status so callers
            // that monitor `update()` exceptions do not see it as a failure.
            if matches!(
                e.downcast_ref::<UpdateError>(),
                Some(UpdateError::UpdateAlreadyInProgress)
            ) {
                Ok(UpdateStatus::UpdateInProgress)
            } else {
                Err(e)
            }
        }
    }
}

/// The first 4 bytes of any zstd compressed frame.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Validates that a downloaded patch file is a non-empty, valid zstd archive.
fn validate_compressed_patch(patch_path: &Path) -> anyhow::Result<()> {
    let metadata =
        fs::metadata(patch_path).with_file_context(FileOperation::GetMetadata, patch_path)?;
    let size = metadata.len();
    // These are content-corruption failures: the bytes we received are not a
    // usable patch. Tag each as `CorruptPatch` (as an inner marker, via
    // `.context`) so the failure classifier can categorize it while the
    // detailed, developer-facing message stays the top-level `Display`.
    if size == 0 {
        return Err(UpdateError::CorruptPatch)
            .context(format!("Downloaded patch file is empty: {patch_path:?}"));
    }
    // A valid zstd frame is at least 4 bytes (magic number).
    if size < 4 {
        return Err(UpdateError::CorruptPatch).context(format!(
            "Downloaded patch file is too small ({size} bytes) to be a valid zstd archive: {patch_path:?}"
        ));
    }
    let mut file =
        fs::File::open(patch_path).with_file_context(FileOperation::ReadFile, patch_path)?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .with_file_context(FileOperation::ReadFile, patch_path)?;
    if magic != ZSTD_MAGIC {
        return Err(UpdateError::CorruptPatch).context(format!(
            "Downloaded patch file does not have valid zstd magic bytes \
            (expected {ZSTD_MAGIC:02x?}, got {magic:02x?}). The download may be corrupt: {patch_path:?}"
        ));
    }
    Ok(())
}

/// Read wrapper that counts bytes read into a shared `AtomicU64`.
struct CountingReader<R> {
    inner: R,
    bytes_read: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

/// Read+Seek wrapper that counts bytes read, seek calls, tracks the last
/// seek-target position, and records whether a `read` ever returned `0` (EOF)
/// for a non-empty buffer. Used to wrap the base reader inside `inflate` so we
/// can report exactly where bipatch's interaction with the base reader was
/// when an error occurred and distinguish a base-reader EOF from a truncated
/// patch stream.
struct CountingReadSeek<RS> {
    inner: RS,
    bytes_read: std::sync::Arc<std::sync::atomic::AtomicU64>,
    seek_count: std::sync::Arc<std::sync::atomic::AtomicU64>,
    last_seek_pos: std::sync::Arc<std::sync::atomic::AtomicU64>,
    hit_eof: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl<RS: Read> Read for CountingReadSeek<RS> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 && !buf.is_empty() {
            self.hit_eof
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.bytes_read
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

impl<RS: Seek> Seek for CountingReadSeek<RS> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        let new_pos = self.inner.seek(pos)?;
        self.last_seek_pos
            .store(new_pos, std::sync::atomic::Ordering::Relaxed);
        self.seek_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(new_pos)
    }
}

/// Write wrapper that counts bytes written into a shared `AtomicU64`.
struct CountingWriter<W> {
    inner: W,
    bytes_written: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl<W: std::io::Write> std::io::Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes_written
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Snapshot of all the byte counters that `inflate` keeps, used to format a
/// single-line diagnostic string for every error path. Field order in the
/// formatted output mirrors the data-flow direction: compressed input on disk
/// → zstd decoder → bipatch → output file. The base reader counters live to
/// the side because bipatch interleaves reads from the patch and the base.
struct InflateDiagnostics {
    patch_file_size: u64,
    base_total_size: u64,
    decompressed: u64,
    base_bytes_read: u64,
    base_seek_count: u64,
    base_last_seek_pos: u64,
    output_bytes_written: u64,
}

impl Display for InflateDiagnostics {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "patch_file={}b base_size={}b decompressed={}b \
             base_read={}b base_last_seek_pos={} base_seeks={} \
             output_written={}b",
            self.patch_file_size,
            self.base_total_size,
            self.decompressed,
            self.base_bytes_read,
            self.base_last_seek_pos,
            self.base_seek_count,
            self.output_bytes_written,
        )
    }
}

/// Given a path to a patch file, and a base file, apply the patch to the base
/// and write the result to the output path.
///
/// The patch is zstd-compressed bipatch data; bipatch reads it through a
/// streaming zstd decoder, so a zstd error surfaces as bipatch's error.
///
/// On any error, the returned `anyhow::Result` carries a diagnostic context
/// line containing byte counters for every stream involved in the inflate
/// pipeline. This lets in-the-wild failures (where we don't have a debugger)
/// report exactly where in the pipeline a failure happened — was bipatch
/// truncated mid-stream, did the base reader return short, did the output
/// write fail, etc.
fn inflate<RS>(patch_path: &Path, base_r: RS, output_path: &Path) -> anyhow::Result<()>
where
    RS: Read + Seek,
{
    use std::io::{BufReader, BufWriter, SeekFrom};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    // Validate the compressed patch before attempting decompression.
    validate_compressed_patch(patch_path)?;

    // Capture sizes up front for diagnostic context.
    let patch_file_size = fs::metadata(patch_path).map(|m| m.len()).unwrap_or(0);

    shorebird_info!(
        "Inflating patch from {:?} ({} bytes)",
        patch_path,
        patch_file_size
    );

    // Open all our files first for error clarity.
    let compressed_patch_r = BufReader::new(
        fs::File::open(patch_path).with_file_context(FileOperation::ReadFile, patch_path)?,
    );
    let output_file_w =
        fs::File::create(output_path).with_file_context(FileOperation::CreateFile, output_path)?;
    crate::crash_point::crash_point("inflate output created");

    // Probe the base size by seeking to end, then reset. This also gives us
    // the first chance to discover problems with the base reader (e.g. an iOS
    // CFileProvider returning a bad handle) before we hand it off to bipatch
    // where any error would surface obliquely.
    let mut base_r = base_r;
    let base_total_size = base_r.seek(SeekFrom::End(0)).with_context(|| {
        format!(
            "Probing base reader size failed (seek to end). patch_file={}b",
            patch_file_size
        )
    })?;
    base_r.seek(SeekFrom::Start(0)).with_context(|| {
        format!(
            "Resetting base reader to start failed. patch_file={}b base_size={}b",
            patch_file_size, base_total_size
        )
    })?;

    shorebird_debug!("Base file size: {} bytes", base_total_size);

    let decompressed = Arc::new(AtomicU64::new(0));
    let base_bytes_read = Arc::new(AtomicU64::new(0));
    let base_seek_count = Arc::new(AtomicU64::new(0));
    let base_last_seek_pos = Arc::new(AtomicU64::new(0));
    let base_hit_eof = Arc::new(AtomicBool::new(false));
    let output_bytes_written = Arc::new(AtomicU64::new(0));

    let snapshot = || InflateDiagnostics {
        patch_file_size,
        base_total_size,
        decompressed: decompressed.load(Ordering::Relaxed),
        base_bytes_read: base_bytes_read.load(Ordering::Relaxed),
        base_seek_count: base_seek_count.load(Ordering::Relaxed),
        base_last_seek_pos: base_last_seek_pos.load(Ordering::Relaxed),
        output_bytes_written: output_bytes_written.load(Ordering::Relaxed),
    };

    let patch_r = zstd::Decoder::with_buffer(compressed_patch_r)
        .context(UpdateError::CorruptPatch)
        .with_context(|| format!("Failed to start zstd decoder. {}", snapshot()))?;
    let patch_r_counted = CountingReader {
        inner: patch_r,
        bytes_read: Arc::clone(&decompressed),
    };
    let base_r_counted = CountingReadSeek {
        inner: base_r,
        bytes_read: Arc::clone(&base_bytes_read),
        seek_count: Arc::clone(&base_seek_count),
        last_seek_pos: Arc::clone(&base_last_seek_pos),
        hit_eof: Arc::clone(&base_hit_eof),
    };

    // bipatch::Reader::new reads the bipatch header (4-byte magic + 4-byte
    // version) and seeks the base reader to learn its length, so this is the
    // first place a malformed patch or a bad base reader can surface.
    let mut fresh_r = bipatch::Reader::new(patch_r_counted, base_r_counted)
        .context(UpdateError::CorruptPatch)
        .with_context(|| format!("Failed to initialize bipatch reader. {}", snapshot()))?;

    // Write out the resulting patched file to the new location, counting
    // bytes via the wrapper. BufWriter is on the inside so the byte count
    // reflects bytes that left bipatch, not bytes that hit disk; that's the
    // signal we actually want (where in the bipatch state machine were we).
    let mut output_w_counted = CountingWriter {
        inner: BufWriter::new(output_file_w),
        bytes_written: Arc::clone(&output_bytes_written),
    };
    let patch_result = apply_patch_stream(
        &mut fresh_r,
        &mut output_w_counted,
        output_path,
        &base_hit_eof,
    );

    let diag = snapshot();
    match patch_result {
        Ok(()) => {
            // One info-level line per inflate, with the diagnostic blob
            // appended, for cross-run forensic comparison (e.g. "did
            // base_size change between this user's last working patch and
            // the broken one?").
            shorebird_info!("Patch successfully applied to {:?}. {}", output_path, diag);
            Ok(())
        }
        Err(patch_err) => {
            shorebird_error!("Patch application failed. {}", diag);
            Err(patch_err).with_context(|| format!("Patch application failed. {}", diag))
        }
    }
}

/// Streams patched bytes from `fresh_r` into `output_w`, attributing read
/// errors to `UpdateError::CorruptPatch` and write/flush errors to
/// `FileOperation::WriteFile` on `output_path`.
///
/// `std::io::copy` would conflate reads and writes into a single `io::Error`,
/// causing `with_file_context(FileOperation::WriteFile, output_path)` to
/// mislabel a truncated patch or a short base snapshot (`UnexpectedEof` on
/// `fresh_r`) as `"Failed to write to file '.../dlc.vmcode': failed to fill
/// whole buffer"` and classify it as `FailureCategory::Filesystem` instead of
/// `FailureCategory::CorruptPatch`.
fn apply_patch_stream<R: Read, W: std::io::Write>(
    fresh_r: &mut R,
    output_w: &mut W,
    output_path: &Path,
    base_hit_eof: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = match fresh_r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let err = if e.kind() == std::io::ErrorKind::UnexpectedEof
                    && base_hit_eof.load(std::sync::atomic::Ordering::Relaxed)
                {
                    std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        format!(
                            "{e}: Patch read past the end of the base snapshot. This is most often \
                             caused by using the same version number with a different app binary \
                             than the release that was submitted to Shorebird."
                        ),
                    )
                } else {
                    e
                };
                return Err(anyhow::Error::new(err).context(UpdateError::CorruptPatch));
            }
        };
        output_w
            .write_all(&buf[..n])
            .with_file_context(FileOperation::WriteFile, output_path)?;
    }
    output_w
        .flush()
        .with_file_context(FileOperation::WriteFile, output_path)
}

/// Performs integrity checks on the next boot patch. If the patch fails these checks, the patch
/// will be deleted and the next boot patch will be set to the last successfully booted patch or
/// the base release if there is no last successfully booted patch.
///
/// Returns an error if the patch fails integrity checks, after queueing a
/// `PatchUpdateFailure` event for it (`invalid_signature` when Strict mode's
/// signature check refused it), since the engine then boots without it and
/// nothing else would report why.
pub fn validate_next_boot_patch() -> anyhow::Result<()> {
    with_config(|config| {
        let (_lock, mut state) = load_state(config)?;
        let Some(patch_number) = state.next_boot_patch().map(|p| p.number) else {
            return Ok(());
        };
        let result = state.validate_next_boot_patch();
        if let Err(ref err) = result {
            let event = update_failure_event(
                config,
                state.client_id(),
                "boot_validation",
                patch_number,
                err,
            );
            if let Err(queue_err) = state.queue_event(event) {
                shorebird_error!("Failed to queue boot validation event: {:?}", queue_err);
            }
        }
        result
    })
}

/// The patch which will be run on next boot (which may still be the same
/// as the current boot).
/// This may be changed any time by:
///  1. `update()`
///  2. `start_update_thread()`
///  3. `report_launch_failure()`
fn with_boot_state<T>(f: impl FnOnce(&mut UpdaterState) -> T) -> anyhow::Result<T> {
    // Marked under the config lock, so protected_data_available can't send
    // the report between the failed load and the mark.
    with_config(|config| match load_state(config) {
        Ok((_lock, mut state)) => Ok(f(&mut state)),
        Err(err) => {
            note_unreadable_state_booted_base();
            Err(err)
        }
    })
}

pub fn next_boot_patch() -> anyhow::Result<Option<PatchInfo>> {
    with_boot_state(|state| state.next_boot_patch())
}

/// Path to the code artifact for the next boot patch, or `None` when there is
/// no next patch or the next patch is asset-only.
pub fn next_boot_patch_path() -> anyhow::Result<Option<PathBuf>> {
    with_boot_state(|state| state.next_boot_patch_code_path())
}

/// Path to the patched assets directory for the next boot patch, or `None`
/// when there is no next patch or it carries no patched assets.
pub fn next_boot_patch_assets_dir() -> anyhow::Result<Option<PathBuf>> {
    with_boot_state(|state| state.next_boot_patch_assets_dir())
}

/// The patch this process is using, set at `report_launch_start` and
/// surfaced over FFI as `shorebird_current_boot_patch_number`. `None`
/// means the process is running the base release. Survives server-driven
/// rollbacks of the running patch — the process is still using it.
pub fn running_patch() -> anyhow::Result<Option<PatchInfo>> {
    with_state(|state| Ok(state.running_patch()))
}

pub fn report_launch_start() -> anyhow::Result<()> {
    shorebird_info!("Reporting launch start.");
    // The engine has loaded the release snapshot by now, so the crash
    // handler can find it.
    crate::crash_reporting::refresh_images();

    with_mut_state(|state| {
        let next_boot_patch = state.next_boot_patch();
        // Capture what this run is using. None means we're booting the base
        // release. Backed by a session-scoped global, not by PatchesState
        // on disk, so this is in-memory only — the record_boot_start_for_patch
        // call below is the only disk write on this path.
        state.set_running_patch(next_boot_patch.as_ref().map(|p| p.number));
        if let Some(next_boot_patch) = next_boot_patch {
            state.record_boot_start_for_patch(next_boot_patch.number)?;
        }
        Ok(())
    })
}

/// The engine has built its Shell but hasn't launched Dart: disarms crash
/// capture and clears the boot breadcrumb without promoting the patch, so a
/// process that ends before [`report_launch_resumed`] (an engine created and
/// never run) doesn't blame the release or mark the patch Bad. The patch stays
/// the running patch. Clears only a breadcrumb naming the running patch, so
/// another process's boot stays armed. Skips the state when this process runs
/// the base release.
pub fn report_launch_paused() -> anyhow::Result<()> {
    if crate::config::launch_outcome_reported() {
        return Ok(());
    }
    if with_config(|_| Ok(())).is_err() {
        return Ok(());
    }
    crate::crash_reporting::pause();
    let Some(patch_number) = crate::config::running_patch_number() else {
        return Ok(());
    };
    shorebird_info!("Reporting launch paused.");
    with_mut_state(|state| state.lifecycle_mut().record_boot_pause(patch_number))
}

/// The engine is launching the root isolate: re-arms crash capture if opted in
/// and arms the boot breadcrumb again for the running patch, the one this
/// process loaded, whatever `next_boot_patch` says by now. A death from here
/// until [`report_launch_success`] or [`report_launch_failure`] is a death
/// booting the patch. A no-op once this process reported its outcome (nothing
/// would clear the breadcrumb again).
pub fn report_launch_resumed() -> anyhow::Result<()> {
    if crate::config::launch_outcome_reported() {
        return Ok(());
    }
    if with_config(|_| Ok(())).is_err() {
        return Ok(());
    }
    crate::crash_reporting::resume();
    let Some(patch_number) = crate::config::running_patch_number() else {
        return Ok(());
    };
    shorebird_info!("Reporting launch resumed.");
    with_mut_state(|state| state.lifecycle_mut().record_boot_resume(patch_number))
}

/// Report that the current active path failed to launch.
/// This will mark the patch as bad and activate the next best patch.
pub fn report_launch_failure() -> anyhow::Result<()> {
    shorebird_info!("Reporting failed launch.");
    crate::config::set_launch_outcome_reported();
    record_launch_failure(None)
}

/// Marks the booting patch bad and queues its failure event. With
/// `only_patch`, acts only when the breadcrumb names that patch.
fn record_launch_failure(only_patch: Option<usize>) -> anyhow::Result<()> {
    with_config(|config| {
        let (_lock, mut state) = load_state(config)?;

        let patch = state.currently_booting_patch().ok_or(anyhow::Error::from(
            UpdateError::InvalidState("currently_booting_patch is None".to_string()),
        ))?;
        if only_patch.is_some_and(|n| n != patch.number) {
            shorebird_info!(
                "Launch failure is for patch {:?}, but patch {} is booting; ignoring it.",
                only_patch,
                patch.number
            );
            return Ok(());
        }
        // Ignore the error here, we'll try to activate the next best patch
        // even if we fail to mark this one as bad (because it was already bad).
        let mark_result = state.record_boot_failure_for_patch(patch.number);
        if mark_result.is_err() {
            shorebird_error!("Failed to mark patch as bad: {:?}", mark_result);
        }
        // The engine boots base code after a patch fails to load, so the
        // patch check this launch sends must not name the failed patch.
        state.set_running_patch(None);
        let client_id = state.client_id();
        let message = format!("engine_report: patch {} failed to launch", patch.number);
        let event = PatchEvent::new(
            config,
            EventType::PatchInstallFailure,
            patch.number,
            client_id,
            Some(&message),
        );
        // Queue the failure event for later sending since right after this
        // function returns the Flutter engine is likely to abort().
        state.queue_event(event)
    })
}

pub fn report_launch_success() -> anyhow::Result<()> {
    shorebird_info!("Reporting successful launch.");
    crate::config::set_launch_outcome_reported();
    record_launch_success(BootToRecord::Breadcrumb)
}

/// Which boot a success report records.
enum BootToRecord {
    /// Whatever patch the breadcrumb names.
    Breadcrumb,
    /// This patch, if the breadcrumb names it.
    Patch(usize),
    /// None: the base release launched, or the report was for another patch.
    Nothing,
}

/// Records the booting patch as booted (as `record` says), reports its first
/// install, and sends queued events, whether or not anything was recorded.
fn record_launch_success(record: BootToRecord) -> anyhow::Result<()> {
    let has_events = with_config(|config| {
        // We can tell the UpdaterState that we have successfully booted from the "next" patch
        // and make that the "current" patch.
        let (_lock, mut state) = load_state(config)?;

        // None means we didn't boot from a patch, so there's nothing to record.
        let booting = state.currently_booting_patch().map(|p| p.number);
        let matches = match record {
            BootToRecord::Breadcrumb => booting.is_some(),
            BootToRecord::Patch(n) => {
                if booting.is_some_and(|b| b != n) {
                    shorebird_info!(
                        "Launch success is for patch {}, but patch {:?} is booting; not recording it.",
                        n,
                        booting
                    );
                }
                booting == Some(n)
            }
            BootToRecord::Nothing => false,
        };
        if matches {
            // Get the last successfully booted patch before we record the boot success.
            let previous_boot_patch = state.last_successfully_booted_patch();

            // None: the patch was rolled back or marked Bad during the boot,
            // so nothing is recorded and no install is reported.
            let booted = state.record_boot_success()?;

            // A patch counts as installed the first time it boots, so a boot
            // of the patch that last booted (including after a newer patch
            // failed and we fell back to it) reports nothing.
            if let Some(booted) = booted {
                if previous_boot_patch.map(|p| p.number) != Some(booted) {
                    let event = PatchEvent::new(
                        config,
                        EventType::PatchInstallSuccess,
                        booted,
                        state.client_id(),
                        None,
                    );
                    queue_or_send_event(&mut state, config, event);
                }
            }
        }
        Ok(!state.copy_events(1).is_empty()
            || (config.crash_reporting && state.pending_crash_report().is_some()))
    })?;

    // Every launch sends what's queued, so events reach the server even when
    // the app never calls update() (auto_update off).
    if has_events {
        spawn_event_flush();
    }
    Ok(())
}

// Launch reports that name the patch the engine loaded (`None`: the base
// release). The engine knows which file it loaded; `next_boot_patch` may have
// moved since it asked (an install in another process, say). Each acts only
// on that patch: a report for a patch other than the one this process
// started is logged and ignored, and success and failure act only when the
// breadcrumb names it.

/// Whether `loaded` is the patch this process started (`running_patch`).
/// Logs and returns false when it isn't.
fn is_running_patch(report: &str, loaded: Option<usize>) -> bool {
    let running = crate::config::running_patch_number();
    if running != loaded {
        shorebird_info!(
            "Launch {} is for patch {:?}, but this process runs {:?}; ignoring it.",
            report,
            loaded,
            running
        );
        return false;
    }
    true
}

/// [`report_launch_start`] for the patch the engine loaded. Records `loaded`
/// as the running patch and arms the breadcrumb for it if it's installed,
/// whatever `next_boot_patch` says by now.
pub fn report_launch_start_for_patch(loaded: Option<usize>) -> anyhow::Result<()> {
    shorebird_info!("Reporting launch start for patch {:?}.", loaded);
    crate::crash_reporting::refresh_images();
    with_mut_state(|state| {
        state.set_running_patch(loaded);
        let Some(n) = loaded else {
            return Ok(());
        };
        let next_boot = state.lifecycle().pointers().next_boot_patch;
        if next_boot != Some(n) {
            shorebird_info!(
                "Engine loaded patch {}, next boot is now {:?}.",
                n,
                next_boot
            );
        }
        // Arms the patch that is running, like a resume: it must be
        // installed, not necessarily next boot.
        state.lifecycle_mut().record_boot_resume(n)
    })
}

/// [`report_launch_paused`] for the patch the engine loaded.
pub fn report_launch_paused_for_patch(loaded: Option<usize>) -> anyhow::Result<()> {
    if !is_running_patch("paused", loaded) {
        return Ok(());
    }
    report_launch_paused()
}

/// [`report_launch_resumed`] for the patch the engine loaded.
pub fn report_launch_resumed_for_patch(loaded: Option<usize>) -> anyhow::Result<()> {
    if !is_running_patch("resumed", loaded) {
        return Ok(());
    }
    report_launch_resumed()
}

/// [`report_launch_success`] for the patch the engine loaded. Queued events
/// are sent even when the report is ignored.
pub fn report_launch_success_for_patch(loaded: Option<usize>) -> anyhow::Result<()> {
    shorebird_info!("Reporting successful launch of patch {:?}.", loaded);
    // An ignored report (another patch) is no outcome for this launch.
    let running = is_running_patch("success", loaded);
    if running {
        crate::config::set_launch_outcome_reported();
    }
    let record = match loaded {
        Some(n) if running => BootToRecord::Patch(n),
        // The base release, or a report for another patch: nothing to
        // record, but send what's queued.
        _ => BootToRecord::Nothing,
    };
    record_launch_success(record)
}

/// [`report_launch_failure`] for the patch the engine loaded. A base release
/// that fails to launch has no patch to roll back: nothing is recorded.
pub fn report_launch_failure_for_patch(loaded: Option<usize>) -> anyhow::Result<()> {
    shorebird_info!("Reporting failed launch of patch {:?}.", loaded);
    if !is_running_patch("failure", loaded) {
        return Ok(());
    }
    crate::config::set_launch_outcome_reported();
    let Some(n) = loaded else {
        return Ok(());
    };
    record_launch_failure(Some(n))
}

/// This does not return status.  The only output is the change to the saved
/// cache. The Engine calls this during boot and it will check for an update
/// and install it if available. Returns the thread's handle, which the engine
/// drops and tests join.
pub fn start_update_thread() -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let result = update(None);
        let status = match result {
            Ok(status) => status,
            Err(err) => {
                shorebird_error!("Update failed: {:?}", err);
                UpdateStatus::UpdateHadError
            }
        };
        shorebird_info!("Update thread finished with status: {}", status);
    })
}

#[cfg(test)]
mod tests {
    use serial_test::serial;
    use std::fs;
    use std::path::Path;
    use std::sync::Mutex;
    use tempfile::TempDir;

    use crate::{
        cache::UpdaterState,
        config::{testing_reset_config, with_config},
        events::EventType,
        network::{
            testing_set_network_hooks, CreatePatchEventRequest, NetworkHooks, PatchCheckResponse,
        },
        test_utils::{install_fake_patch, write_fake_apk},
        with_state, ExternalFileProvider, Patch,
    };

    #[derive(Debug, Clone)]
    pub struct FakeExternalFileProvider {}
    impl ExternalFileProvider for FakeExternalFileProvider {
        fn open(&self) -> anyhow::Result<Box<dyn crate::ReadSeek>> {
            Ok(Box::new(std::io::Cursor::new(vec![])))
        }
    }

    pub fn init_for_testing(tmp_dir: &TempDir, base_url: Option<&str>) {
        init_for_testing_with_yaml(tmp_dir, base_url, "");
    }

    /// Like [`init_for_testing`], with `extra_yaml` appended to the
    /// shorebird.yaml (e.g. `patch_public_key` / `patch_verification`).
    pub fn init_for_testing_with_yaml(tmp_dir: &TempDir, base_url: Option<&str>, extra_yaml: &str) {
        init_for_testing_at(tmp_dir.path(), base_url, extra_yaml);
    }

    /// Like [`init_for_testing_with_yaml`], in a directory that outlives
    /// this process (a crash test's child process).
    pub fn init_for_testing_at(dir: &Path, base_url: Option<&str>, extra_yaml: &str) {
        testing_reset_config();
        let cache_dir = dir.to_str().unwrap().to_string();
        let mut yaml = "app_id: 1234".to_string();
        if let Some(url) = base_url {
            yaml += &format!("\nbase_url: {}", url);
        }
        yaml += extra_yaml;

        let libapp_path = dir.join("lib/arch/libapp.so").to_str().unwrap().to_string();

        crate::init(
            crate::AppConfig {
                app_storage_dir: cache_dir.clone(),
                code_cache_dir: cache_dir.clone(),
                release_version: "1.0.0+1".to_string(),
                host_bundle_id: None,
                original_libapp_paths: vec![libapp_path],
            },
            Box::new(FakeExternalFileProvider {}),
            &yaml,
        )
        .unwrap();
    }

    #[serial]
    #[test]
    fn subsequent_init_calls_do_not_update_config() {
        let tmp_dir = TempDir::new().unwrap();

        testing_reset_config();
        let cache_dir = tmp_dir.path().to_str().unwrap().to_string();
        let mut yaml = "app_id: 1234".to_string();

        assert_eq!(
            crate::init(
                crate::AppConfig {
                    app_storage_dir: cache_dir.clone(),
                    code_cache_dir: cache_dir.clone(),
                    release_version: "1.0.0+1".to_string(),
                    host_bundle_id: None,
                    original_libapp_paths: vec!["/dir/lib/arch/libapp.so".to_string()],
                },
                Box::new(FakeExternalFileProvider {}),
                &yaml,
            ),
            Ok(())
        );

        with_config(|config| {
            assert_eq!(config.app_id, "1234");
            Ok(())
        })
        .unwrap();

        // Attempt to init a second time with a different app_id.
        yaml = "app_id: 5678".to_string();
        assert_eq!(
            crate::init(
                crate::AppConfig {
                    app_storage_dir: cache_dir.clone(),
                    code_cache_dir: cache_dir.clone(),
                    release_version: "1.0.0+1".to_string(),
                    host_bundle_id: None,
                    original_libapp_paths: vec!["/dir/lib/arch/libapp.so".to_string()],
                },
                Box::new(FakeExternalFileProvider {}),
                &yaml,
            ),
            Err(crate::InitError::AlreadyInitialized)
        );

        // Verify that the app_id is still the original value.
        with_config(|config| {
            assert_eq!(config.app_id, "1234");
            Ok(())
        })
        .unwrap();
    }

    #[serial]
    #[test]
    fn ignore_version_after_marked_bad() -> anyhow::Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        // Install a fake patch.
        install_fake_patch(1)?;
        assert!(crate::next_boot_patch()?.is_some());
        // pretend we booted from it
        crate::report_launch_start()?;
        crate::report_launch_success()?;
        assert!(crate::next_boot_patch()?.is_some());
        with_state(|state| {
            assert!(!state.is_known_bad_patch(1));
            Ok(())
        })?;
        // boot again, this time failing
        crate::report_launch_start()?;
        crate::report_launch_failure()?;
        // Technically might need to "reload"
        // ask for current patch (should get none).
        assert!(crate::next_boot_patch()?.is_none());
        with_state(|state| {
            assert!(state.is_known_bad_patch(1));
            Ok(())
        })?;

        Ok(())
    }

    #[serial]
    #[test]
    fn reports_patch_install_failure_if_patch_was_booting() -> anyhow::Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        install_fake_patch(1)?;
        with_config(|config| {
            let mut state = UpdaterState::load_or_new_on_error(
                &config.storage_dir,
                &config.download_dir,
                &config.release_version,
                config.patch_public_key.as_deref(),
                config.patch_verification,
            )?;
            assert_eq!(state.next_boot_patch().unwrap().number, 1);
            Ok(())
        })?;

        // Pretend we started to boot from it, but don't report success or failure.
        crate::report_launch_start()?;
        with_state(|state| {
            assert_eq!(state.currently_booting_patch().unwrap().number, 1);
            // We should have no queued events
            assert!(state.copy_events(1).is_empty());
            Ok(())
        })?;

        // Pretend we're starting the app a second time
        init_for_testing(&tmp_dir, None);

        with_state(|state| {
            assert!(state.currently_booting_patch().is_none());
            // We should now have a queued PatchInstallFailure event
            let events = state.copy_events(1);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].identifier, EventType::PatchInstallFailure);
            Ok(())
        })?;

        Ok(())
    }

    #[test]
    fn macos_patch_base_prefers_engine_base() {
        let tmp_dir = TempDir::new().unwrap();
        let libapp_path = tmp_dir.path().join("App");
        std::fs::write(&libapp_path, b"whole binary").unwrap();
        let engine_base: Box<dyn crate::ReadSeek> =
            Box::new(std::io::Cursor::new(b"dart regions".to_vec()));

        let mut base = super::macos_patch_base(Ok(engine_base), &libapp_path).unwrap();
        let mut contents = Vec::new();
        base.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"dart regions");
    }

    #[test]
    fn macos_patch_base_falls_back_to_whole_file() {
        let tmp_dir = TempDir::new().unwrap();
        let libapp_path = tmp_dir.path().join("App");
        std::fs::write(&libapp_path, b"whole binary").unwrap();

        let mut base =
            super::macos_patch_base(Err(anyhow::anyhow!("CFile open failed")), &libapp_path)
                .unwrap();
        let mut contents = Vec::new();
        base.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"whole binary");
    }

    #[test]
    fn macos_patch_base_errors_without_engine_base_or_file() {
        let tmp_dir = TempDir::new().unwrap();
        let libapp_path = tmp_dir.path().join("missing");

        assert!(
            super::macos_patch_base(Err(anyhow::anyhow!("CFile open failed")), &libapp_path)
                .is_err()
        );
    }

    #[test]
    fn hash_matches() {
        let tmp_dir = TempDir::new().unwrap();

        let input_path = tmp_dir.path().join("input");
        fs::write(&input_path, "hello world").unwrap();

        let expected = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
        assert!(super::check_hash(&input_path, expected).is_ok());

        // modify hash to not match
        let expected = "a94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
        // We don't check the full error string because it contains a path
        // which varies on each run.
        assert!(super::check_hash(&input_path, expected)
            .unwrap_err()
            .to_string()
            .contains("Update rejected: hash mismatch. Update was downloaded"));

        // invalid hashes should not match either
        let expected = "foo";
        assert_eq!(
            super::check_hash(&input_path, expected)
                .unwrap_err()
                .to_string(),
            "Invalid hash string from server."
        );

        // Server used to send "#" and we'd allow it, but now we don't.
        let expected = "#";
        assert_eq!(
            super::check_hash(&input_path, expected)
                .unwrap_err()
                .to_string(),
            "Invalid hash string from server."
        );
    }

    #[serial]
    #[test]
    fn init_missing_yaml() {
        let tmp_dir = TempDir::new().unwrap();
        let cache_dir = tmp_dir.path().to_str().unwrap().to_string();
        assert_eq!(
            crate::init(
                crate::AppConfig {
                    app_storage_dir: cache_dir.clone(),
                    code_cache_dir: cache_dir.clone(),
                    release_version: "1.0.0+1".to_string(),
                    host_bundle_id: None,
                    original_libapp_paths: vec!["original_libapp_path".to_string()],
                },
                Box::new(FakeExternalFileProvider {}),
                "",
            ),
            Err(crate::InitError::InvalidArgument(
                "yaml".to_string(),
                "missing required field: app_id".to_string()
            ))
        );
    }

    #[serial]
    #[test]
    fn init_invalid_patch_verification() {
        testing_reset_config();
        let tmp_dir = TempDir::new().unwrap();
        let cache_dir = tmp_dir.path().to_str().unwrap().to_string();
        let yaml = r#"
app_id: test_app
patch_verification: bogus_mode
"#;
        let result = crate::init(
            crate::AppConfig {
                app_storage_dir: cache_dir.clone(),
                code_cache_dir: cache_dir.clone(),
                release_version: "1.0.0+1".to_string(),
                host_bundle_id: None,
                original_libapp_paths: vec!["original_libapp_path".to_string()],
            },
            Box::new(FakeExternalFileProvider {}),
            yaml,
        );
        match result {
            Err(crate::InitError::InvalidArgument(field, msg)) => {
                assert_eq!(field, "yaml");
                assert!(
                    msg.contains("invalid value for patch_verification"),
                    "Expected 'invalid value for patch_verification' in error message, got: {}",
                    msg
                );
            }
            _ => panic!("Expected InvalidArgument error, got: {:?}", result),
        }
    }

    fn init_with_base_url(tmp_dir: &TempDir, base_url: &str) -> Result<(), crate::InitError> {
        testing_reset_config();
        let cache_dir = tmp_dir.path().to_str().unwrap().to_string();
        crate::init(
            crate::AppConfig {
                app_storage_dir: cache_dir.clone(),
                code_cache_dir: cache_dir,
                release_version: "1.0.0+1".to_string(),
                host_bundle_id: None,
                original_libapp_paths: vec![tmp_dir
                    .path()
                    .join("lib/arch/libapp.so")
                    .to_str()
                    .unwrap()
                    .to_string()],
            },
            Box::new(FakeExternalFileProvider {}),
            &format!("app_id: test_app\nbase_url: {base_url}\n"),
        )
    }

    #[serial]
    #[test]
    fn init_refuses_a_base_url_that_is_not_https() {
        let tmp_dir = TempDir::new().unwrap();
        crate::network::testing_with_https_required(|| {
            for url in ["http://localhost:8080", "ftp://example.com", "example.com"] {
                assert_eq!(
                    init_with_base_url(&tmp_dir, url),
                    Err(crate::InitError::InvalidArgument(
                        "base_url".to_string(),
                        url.to_string()
                    ))
                );
                // Not initialized: the app runs its base release.
                assert!(with_config(|_| Ok(())).is_err());
            }
            assert_eq!(init_with_base_url(&tmp_dir, "HTTPS://example.com"), Ok(()));
        });
    }

    /// Offers `patch` from the patch check, with a download hook that fails
    /// the test if called.
    fn offer_patch(patch: fn() -> Patch) {
        static OFFER: Mutex<Option<fn() -> Patch>> = Mutex::new(None);
        *OFFER.lock().unwrap() = Some(patch);
        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: Some(OFFER.lock().unwrap().unwrap()()),
                    rolled_back_patch_numbers: None,
                })
            },
            |url, _dest, _resume, _on_response| panic!("unexpected download of {url}"),
            |_url, _event| Ok(()),
        );
    }

    #[serial]
    #[test]
    fn a_patch_offered_over_http_is_refused_before_download() -> anyhow::Result<()> {
        fn manifest(
            manifest_url: &str,
            blob_base_url: &str,
        ) -> crate::network::PatchAssetManifestRef {
            crate::network::PatchAssetManifestRef {
                manifest_url: manifest_url.to_string(),
                blob_base_url: blob_base_url.to_string(),
                hash: "00".repeat(32),
                hash_signature: None,
            }
        }
        let offers: [fn() -> Patch; 4] = [
            || Patch::code(1, "http://example.com/patch/1", "abc123"),
            || Patch::code(1, "patch/1", "abc123"),
            || Patch {
                number: 1,
                asset_manifest: Some(manifest(
                    "http://example.com/manifest.json",
                    "https://example.com/blobs",
                )),
                ..Default::default()
            },
            || Patch {
                asset_manifest: Some(manifest(
                    "https://example.com/manifest.json",
                    "http://example.com/blobs",
                )),
                ..Patch::code(1, "https://example.com/patch/1", "abc123")
            },
        ];
        for offer in offers {
            let tmp_dir = TempDir::new().unwrap();
            init_for_testing(&tmp_dir, None);
            offer_patch(offer);
            crate::network::testing_with_https_required(|| -> anyhow::Result<()> {
                assert!(!super::check_for_downloadable_update(None)?);
                let err = super::update(None).unwrap_err();
                assert_eq!(
                    err.downcast_ref::<crate::UpdateError>(),
                    Some(&crate::UpdateError::BadServerResponse)
                );
                Ok(())
            })?;
            // A failed check, nothing more: no event, and the patch isn't
            // recorded (so not Bad either).
            with_state(|state| {
                assert!(state.copy_events(10).is_empty());
                Ok(())
            })?;
            assert!(!tmp_dir.path().join("patches/1").exists());
        }
        Ok(())
    }

    #[serial]
    #[test]
    fn reports_patch_download_on_update() -> anyhow::Result<()> {
        let mut server = mockito::Server::new();
        let download_url = format!("{}/patch/1", server.url());
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch {
                number: 1,
                download_url: Some(download_url.to_string()),
                // Generated by `string_patch "hello world" "hello tests"`
                hash: Some(
                    "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45".to_string(),
                ),
                ..Default::default()
            }),
            rolled_back_patch_numbers: Some(vec![2]),
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let _ = server
            .mock("GET", "/patch/1")
            .with_status(200)
            .with_body(
                // Generated by `string_patch "hello world" "hello tests"`
                [
                    40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0,
                    0, 0, 0, 5, 116, 101, 115, 116, 115, 0,
                ],
            )
            .create();
        let event_mock = server
            .mock("POST", "/api/v1/patches/events")
            .with_status(201)
            .match_body(mockito::Matcher::PartialJsonString(
                r#"
                    {
                        "event": {
                            "app_id": "1234",
                            "type": "__patch_download__",
                            "patch_number": 1,
                            "release_version": "1.0.0+1"
                        }
                    }"#
                .to_string(),
            ))
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        // Install the base apk to allow the "downloaded" patch 1 to successfully inflate and install.
        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        let result = super::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        // Assert that the patch download event was sent and left the queue.
        event_mock.expect(1).assert();
        with_state(|state| {
            assert!(state.copy_events(10).is_empty());
            Ok(())
        })
    }

    #[serial]
    #[test]
    fn returns_update_installed_if_reporting_patch_download_fails() -> anyhow::Result<()> {
        let mut server = mockito::Server::new();
        let download_url = format!("{}/patch/1", server.url());
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch {
                number: 1,
                download_url: Some(download_url.to_string()),
                // Generated by `string_patch "hello world" "hello tests"`
                hash: Some(
                    "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45".to_string(),
                ),
                ..Default::default()
            }),
            rolled_back_patch_numbers: Some(vec![2]),
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let _ = server
            .mock("GET", "/patch/1")
            .with_status(200)
            .with_body(
                // Generated by `string_patch "hello world" "hello tests"`
                [
                    40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0,
                    0, 0, 0, 5, 116, 101, 115, 116, 115, 0,
                ],
            )
            .create();
        let event_mock = server
            .mock("POST", "/api/v1/patches/events")
            .with_status(503)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        // Install the base apk to allow the "downloaded" patch 1 to successfully inflate and install.
        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        let result = super::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        // The download event was tried once and stays queued for a retry.
        event_mock.expect(1).assert();
        with_state(|state| {
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].identifier, EventType::PatchDownload);
            Ok(())
        })
    }

    #[serial]
    #[test]
    fn report_launch_result_with_no_current_patch() {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        assert!(crate::report_launch_start().is_ok());
        assert_eq!(
            crate::report_launch_failure()
                .unwrap_err()
                .downcast::<crate::UpdateError>()
                .unwrap(),
            crate::UpdateError::InvalidState("currently_booting_patch is None".to_string())
        );
        assert!(crate::report_launch_success().is_ok());
    }

    #[serial]
    #[test]
    fn report_launch_success_with_patch() {
        use crate::cache::UpdaterState;
        use crate::config::with_config;
        let patch_number = 1;
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        // Install a fake patch.
        install_fake_patch(1).unwrap();

        // Pretend we booted from it.
        crate::report_launch_start().unwrap();
        super::report_launch_success().unwrap();

        with_config(|config| {
            let state = UpdaterState::load_or_new_on_error(
                &config.storage_dir,
                &config.download_dir,
                &config.release_version,
                config.patch_public_key.as_deref(),
                config.patch_verification,
            )?;
            assert_eq!(
                state.last_successfully_booted_patch().unwrap().number,
                patch_number
            );
            Ok(())
        })
        .unwrap();
    }

    #[serial]
    #[test]
    fn report_launch_failure_with_patch() {
        use crate::cache::UpdaterState;
        use crate::config::with_config;
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        // Install a fake patch.
        install_fake_patch(1).unwrap();

        // Pretend we fail to boot from it.
        crate::report_launch_start().unwrap();
        super::report_launch_failure().unwrap();

        with_config(|config| {
            let mut state = UpdaterState::load_or_new_on_error(
                &config.storage_dir,
                &config.download_dir,
                &config.release_version,
                config.patch_public_key.as_deref(),
                config.patch_verification,
            )?;
            // It's now bad.
            assert!(state.next_boot_patch().is_none());
            // And no longer what this process is running.
            assert!(state.running_patch().is_none());
            // And we've queued an event.
            let events = state.copy_events(1);
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].identifier,
                crate::events::EventType::PatchInstallFailure
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn validate_compressed_patch_rejects_empty_file() {
        let tmp_dir = TempDir::new().unwrap();
        let patch_path = tmp_dir.path().join("empty.patch");
        fs::write(&patch_path, b"").unwrap();

        let err = super::validate_compressed_patch(&patch_path)
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty"), "Expected 'empty' in error: {}", err);
    }

    #[test]
    fn validate_compressed_patch_rejects_too_small_file() {
        let tmp_dir = TempDir::new().unwrap();
        let patch_path = tmp_dir.path().join("small.patch");
        fs::write(&patch_path, b"abc").unwrap();

        let err = super::validate_compressed_patch(&patch_path)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("too small"),
            "Expected 'too small' in error: {}",
            err
        );
    }

    #[test]
    fn validate_compressed_patch_rejects_bad_magic() {
        let tmp_dir = TempDir::new().unwrap();
        let patch_path = tmp_dir.path().join("bad_magic.patch");
        fs::write(&patch_path, b"not_zstd_data_here").unwrap();

        let err = super::validate_compressed_patch(&patch_path)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("valid zstd magic bytes"),
            "Expected 'valid zstd magic bytes' in error: {}",
            err
        );
    }

    #[test]
    fn validate_compressed_patch_accepts_valid_zstd_magic() {
        let tmp_dir = TempDir::new().unwrap();
        let patch_path = tmp_dir.path().join("valid.patch");
        // Write zstd magic bytes followed by some data
        let mut data = vec![0x28, 0xB5, 0x2F, 0xFD];
        data.extend_from_slice(b"some_compressed_data");
        fs::write(&patch_path, &data).unwrap();

        assert!(super::validate_compressed_patch(&patch_path).is_ok());
    }

    #[test]
    fn inflate_fails_with_corrupt_zstd_data_reports_bipatch_init_failure() {
        let tmp_dir = TempDir::new().unwrap();
        let patch_path = tmp_dir.path().join("corrupt.patch");
        // Valid zstd magic but garbage content — passes validation but
        // fails during decompression, which bipatch::Reader::new hits when
        // it reads its header.
        let mut data = vec![0x28, 0xB5, 0x2F, 0xFD];
        data.extend_from_slice(b"this is not valid zstd compressed data");
        fs::write(&patch_path, &data).unwrap();

        let output_path = tmp_dir.path().join("output");
        let base = std::io::Cursor::new(b"base content".to_vec());

        let err = super::inflate(&patch_path, base, &output_path).unwrap_err();
        let err_chain = format!("{:#}", err);
        // With the improved diagnostics, bipatch initialization is what
        // ultimately fails to read the header. The decompression error
        // is folded into the context line so it stays visible.
        assert!(
            err_chain.contains("Failed to initialize bipatch reader"),
            "Expected bipatch init failure as primary, got: {}",
            err_chain
        );
        // Diagnostic byte-counter line must be present for postmortem.
        assert!(
            err_chain.contains("patch_file=") && err_chain.contains("base_size="),
            "Expected diagnostic byte counters in error, got: {}",
            err_chain
        );
    }

    #[test]
    fn inflate_reports_zstd_error_mid_patch() {
        let tmp_dir = TempDir::new().unwrap();

        // Build a fake uncompressed patch that starts with a valid bipatch
        // header (magic 0xB1DF, version 0x1000 as little-endian u32s) so
        // that bipatch::Reader::new succeeds, then truncates partway through
        // the data section so std::io::copy errors mid-stream.
        let mut uncompressed = Vec::new();
        uncompressed.extend_from_slice(&0xB1DFu32.to_le_bytes()); // bipatch magic
        uncompressed.extend_from_slice(&0x1000u32.to_le_bytes()); // bipatch version
        uncompressed.extend_from_slice(&vec![0u8; 1024]); // padding the header expects

        let mut compressed = zstd::encode_all(&uncompressed[..], 21).unwrap();

        // Append a corrupt second zstd frame. The decoder finishes the
        // first frame (delivering the bipatch header), then errors on the
        // garbage frame, which bipatch's read returns.
        compressed.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD]); // zstd magic
        compressed.extend_from_slice(&[0xFF; 64]); // garbage

        let patch_path = tmp_dir.path().join("corrupt_frame.patch");
        fs::write(&patch_path, &compressed).unwrap();

        let output_path = tmp_dir.path().join("output");
        let base = std::io::Cursor::new(b"base content".to_vec());

        let err = super::inflate(&patch_path, base, &output_path).unwrap_err();
        let err_chain = format!("{:#}", err);

        assert!(
            err_chain.contains("Patch application failed"),
            "Expected patch application failure, got: {}",
            err_chain
        );
        // Diagnostic counters appear on every error path.
        assert!(
            err_chain.contains("patch_file=")
                && err_chain.contains("decompressed=")
                && err_chain.contains("output_written="),
            "Expected diagnostic byte counters, got: {}",
            err_chain
        );
    }

    #[test]
    fn inflate_diagnostics_include_all_counters() {
        // Verifies the InflateDiagnostics format contract: the diagnostic
        // line must include every counter we depend on for postmortem,
        // even when both streams fail very early. If a refactor accidentally
        // drops one of these fields, in-the-wild bug reports lose visibility
        // into where the failure happened.
        let tmp_dir = TempDir::new().unwrap();
        let patch_path = tmp_dir.path().join("corrupt.patch");
        let mut data = vec![0x28, 0xB5, 0x2F, 0xFD];
        data.extend_from_slice(b"junk");
        fs::write(&patch_path, &data).unwrap();

        let output_path = tmp_dir.path().join("output");
        let base = std::io::Cursor::new(b"base bytes for the counter test".to_vec());

        let err = super::inflate(&patch_path, base, &output_path).unwrap_err();
        let err_chain = format!("{:#}", err);

        for needle in [
            "patch_file=",
            "base_size=",
            "decompressed=",
            "base_read=",
            "base_last_seek_pos=",
            "base_seeks=",
            "output_written=",
        ] {
            assert!(
                err_chain.contains(needle),
                "Expected '{}' in diagnostic chain, got: {}",
                needle,
                err_chain
            );
        }
    }

    #[test]
    fn inflate_rejects_invalid_magic() {
        let tmp_dir = TempDir::new().unwrap();
        let patch_path = tmp_dir.path().join("bad.patch");
        fs::write(&patch_path, b"not zstd at all").unwrap();

        let output_path = tmp_dir.path().join("output");
        let base = std::io::Cursor::new(b"base content".to_vec());

        let err = super::inflate(&patch_path, base, &output_path)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("valid zstd magic bytes"),
            "Expected validation error, got: {}",
            err
        );
    }

    #[test]
    fn inflate_with_shorter_base_reports_base_eof_not_output_write_error() {
        // Regression test for shorebird#3876: when the device's base
        // snapshot is shorter than the release snapshot the patch was diffed
        // against, bipatch seeks to/past the end of the base and hits
        // UnexpectedEof ("failed to fill whole buffer"). Previously,
        // `std::io::copy(...).with_file_context(FileOperation::WriteFile, output_path)`
        // blamed the read EOF on writing `dlc.vmcode` and classified the
        // failure as `FailureCategory::Filesystem` instead of `CorruptPatch`.
        let tmp_dir = TempDir::new().unwrap();
        let patch_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/bipatch/text_edit/patch.bin");
        let full_base = fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../fixtures/bipatch/text_edit/base.bin"),
        )
        .unwrap();
        // Truncate the base so bipatch seeks to the end of the shorter base
        // and hits EOF when reading.
        let shorter_base = std::io::Cursor::new(full_base[..full_base.len() / 2].to_vec());
        let output_path = tmp_dir.path().join("dlc.vmcode");

        let err = super::inflate(&patch_path, shorter_base, &output_path).unwrap_err();
        let err_chain = format!("{:#}", err);
        let root_first = super::root_cause_first(&err);

        assert!(
            root_first.starts_with(
                "failed to fill whole buffer: Patch read past the end of the base snapshot."
            ),
            "Expected root_cause_first to lead with base-EOF explanation so 256b truncation preserves it, got: {root_first}"
        );
        assert!(
            !err_chain.contains("Failed to write to file"),
            "Read EOF on base must not be mislabeled as an output write error, got: {err_chain}"
        );
        assert_eq!(
            super::classify_failure(&err),
            super::FailureCategory::CorruptPatch,
            "Base EOF during inflate should classify as CorruptPatch, not Filesystem"
        );
    }

    #[test]
    fn inflate_with_truncated_patch_does_not_blame_base_or_output_file() {
        // When the patch stream itself is truncated (either a truncated zstd
        // frame or a valid zstd frame wrapping a truncated bipatch stream that
        // hits `UnexpectedEof` / "failed to fill whole buffer" mid-apply) while
        // the base snapshot is complete, `base_r` never hits EOF. Both must
        // classify as `CorruptPatch` without falsely blaming the base snapshot
        // or the output file write.
        let tmp_dir = TempDir::new().unwrap();
        let full_patch = fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../fixtures/bipatch/text_edit/patch.bin"),
        )
        .unwrap();
        let full_base = fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../fixtures/bipatch/text_edit/base.bin"),
        )
        .unwrap();
        let output_path = tmp_dir.path().join("dlc.vmcode");

        // Case 1: truncated zstd frame (fails in `bipatch::Reader::new`).
        let truncated_zstd_path = tmp_dir.path().join("truncated_zstd.patch");
        fs::write(&truncated_zstd_path, &full_patch[..30]).unwrap();
        let err = super::inflate(
            &truncated_zstd_path,
            std::io::Cursor::new(full_base.clone()),
            &output_path,
        )
        .unwrap_err();
        let err_chain = format!("{:#}", err);
        assert!(
            !err_chain.contains("Patch read past the end of the base snapshot"),
            "Truncated zstd stream must not blame the base snapshot, got: {err_chain}"
        );
        assert!(
            !err_chain.contains("Failed to write to file"),
            "Truncated zstd stream must not blame output file write, got: {err_chain}"
        );
        assert_eq!(
            super::classify_failure(&err),
            super::FailureCategory::CorruptPatch,
        );

        // Case 2: valid zstd frame whose inner bipatch instruction stream is
        // truncated after the header, so `fresh_r.read` fails mid-stream with
        // `UnexpectedEof` ("failed to fill whole buffer") while `base_hit_eof`
        // is still false.
        let decompressed_bipatch = zstd::decode_all(&full_patch[..]).unwrap();
        let truncated_bipatch =
            zstd::encode_all(&decompressed_bipatch[..decompressed_bipatch.len() / 2], 3).unwrap();
        let truncated_bipatch_path = tmp_dir.path().join("truncated_bipatch.patch");
        fs::write(&truncated_bipatch_path, &truncated_bipatch).unwrap();

        let err = super::inflate(
            &truncated_bipatch_path,
            std::io::Cursor::new(full_base),
            &output_path,
        )
        .unwrap_err();
        let err_chain = format!("{:#}", err);

        assert!(
            err_chain.contains("Patch application failed")
                && err_chain.contains("failed to fill whole buffer"),
            "Expected mid-stream UnexpectedEof during patch application, got: {err_chain}"
        );
        assert!(
            !err_chain.contains("Patch read past the end of the base snapshot"),
            "Truncated bipatch stream must not blame the base snapshot, got: {err_chain}"
        );
        assert!(
            !err_chain.contains("Failed to write to file"),
            "Truncated bipatch stream must not be mislabeled as an output write error, got: {err_chain}"
        );
        assert_eq!(
            super::classify_failure(&err),
            super::FailureCategory::CorruptPatch,
        );
    }

    #[test]
    fn apply_patch_stream_preserves_output_write_error_and_category() {
        // Real write failures on the output file (e.g. disk full) must still
        // report `Failed to write to file` and classify by their OS error kind,
        // not be papered over as `CorruptPatch`.
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut fresh_r = std::io::Cursor::new(b"patched bytes".to_vec());
        let mut output_w = FailingWriter;
        let output_path = std::path::Path::new("/tmp/dlc.vmcode");
        let base_hit_eof = std::sync::atomic::AtomicBool::new(false);

        let err =
            super::apply_patch_stream(&mut fresh_r, &mut output_w, output_path, &base_hit_eof)
                .unwrap_err();
        let err_chain = format!("{:#}", err);

        assert!(
            err_chain.contains("Failed to write to file"),
            "Expected output write context in error chain, got: {err_chain}"
        );
        assert!(
            !err_chain.contains("Patch read past the end of the base snapshot"),
            "Write error must not blame base snapshot, got: {err_chain}"
        );
        assert_eq!(
            super::classify_failure(&err),
            super::FailureCategory::OutOfSpace,
        );
    }

    #[serial]
    #[test]
    fn does_not_download_known_bad_patch() -> anyhow::Result<()> {
        let mut server = mockito::Server::new();
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(crate::network::Patch::code(1, "download_url", "hash")),
            rolled_back_patch_numbers: None,
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let mut updater_state = with_config(|config| {
            let mut state = UpdaterState::load_or_new_on_error(
                &config.storage_dir,
                &config.download_dir,
                &config.release_version,
                config.patch_public_key.as_deref(),
                config.patch_verification,
            )?;

            state.record_boot_failure_for_patch(1)?;

            Ok(state)
        })?;

        // Make sure we're starting with no next boot patch.
        assert!(updater_state.next_boot_patch().is_none());

        let result = super::update(None)?;

        // Ensure that we've skipped the known bad patch.
        assert_eq!(result, crate::UpdateStatus::UpdateIsBadPatch);
        assert!(updater_state.next_boot_patch().is_none());

        Ok(())
    }

    #[serial]
    #[test]
    fn does_not_download_already_installed_patch() -> anyhow::Result<()> {
        let patch_number = 1;
        let mut server = mockito::Server::new();
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch::code(patch_number, "download_url", "#")),
            rolled_back_patch_numbers: None,
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        install_fake_patch(patch_number)?;

        let update_status = super::update(None)?;

        assert_eq!(update_status, crate::UpdateStatus::NoUpdate);

        Ok(())
    }

    /// Queues `queued` events, runs `update()` against a server that answers
    /// every event with `event_status`, asserts `expected_sends` events were
    /// posted, and returns how many are still queued.
    fn update_with_queued_events(
        event_status: usize,
        queued: usize,
        expected_sends: usize,
    ) -> usize {
        let mut server = mockito::Server::new();
        let check_response = PatchCheckResponse {
            patch_available: false,
            patch: None,
            rolled_back_patch_numbers: None,
        };
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(serde_json::to_string(&check_response).unwrap())
            .create();
        let event_mock = server
            .mock("POST", "/api/v1/patches/events")
            .with_status(event_status)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let config = super::copy_update_config().unwrap();
        super::with_mut_state(|state| {
            for _ in 0..queued {
                state.queue_event(crate::events::PatchEvent::new(
                    &config,
                    EventType::PatchInstallFailure,
                    1,
                    state.client_id(),
                    Some("engine_report: patch 1 failed to launch"),
                ))?;
            }
            Ok(())
        })
        .unwrap();

        super::update(None).unwrap();
        event_mock.expect(expected_sends).assert();
        with_state(|state| Ok(state.copy_events(100).len())).unwrap()
    }

    #[serial]
    #[test]
    fn update_sends_up_to_three_queued_events_and_keeps_the_rest() {
        assert_eq!(update_with_queued_events(201, 5, 3), 2);
    }

    #[serial]
    #[test]
    fn unsent_events_stay_queued_and_stop_the_flush() {
        // A 5xx (or no network) may succeed later: keep the event, and don't
        // send the ones behind it to a server that's failing.
        assert_eq!(update_with_queued_events(503, 2, 1), 2);
    }

    #[serial]
    #[test]
    fn events_the_server_refuses_are_dropped() {
        // A 4xx gets the same answer every time, so the event is dropped
        // rather than blocking the queue.
        assert_eq!(update_with_queued_events(400, 2, 2), 0);
    }

    #[serial]
    #[test]
    fn only_refusals_of_the_event_itself_drop_it() {
        // A proxy's 403 or a rate limit's 429 isn't about the event, so the
        // event is kept for the next flush.
        assert_eq!(update_with_queued_events(403, 2, 1), 2);
        assert_eq!(update_with_queued_events(429, 2, 1), 2);
        assert_eq!(update_with_queued_events(422, 2, 2), 0);
    }

    #[serial]
    #[test]
    fn offline_events_stay_queued() {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: false,
                    patch: None,
                    rolled_back_patch_numbers: None,
                })
            },
            crate::network::UNEXPECTED_DOWNLOAD,
            |_url, _event| Err(crate::network::NetworkError::Transport.into()),
        );
        install_fake_patch(1).unwrap();
        crate::report_launch_start().unwrap();
        crate::report_launch_success().unwrap();
        super::update(None).unwrap();

        let events = with_state(|state| Ok(state.copy_events(10))).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].identifier, EventType::PatchInstallSuccess);
    }

    #[serial]
    #[test]
    fn update_skips_its_flush_while_another_is_running() {
        // A launch flush stuck on the network must not hold up the patch
        // check; the running flush covers the queue. 0 sends: the mock
        // asserts update() didn't post while the lock was held.
        let _running = super::EVENT_FLUSH_LOCK.lock().unwrap();
        assert_eq!(update_with_queued_events(201, 2, 0), 2);
    }

    /// Every event the updater sent, in order. A static because network hooks
    /// are `fn` pointers, which can't capture one.
    static SENT_EVENTS: Mutex<Vec<crate::events::PatchEvent>> = Mutex::new(Vec::new());

    fn record_event(_url: &str, request: CreatePatchEventRequest) -> anyhow::Result<()> {
        SENT_EVENTS.lock().unwrap().push(request.event);
        Ok(())
    }

    #[serial]
    #[test]
    fn falling_back_to_an_installed_patch_does_not_report_it_again() -> anyhow::Result<()> {
        // shorebird#3537: patch 1 installs, patch 2 fails to boot, the app
        // falls back to patch 1. Billing counts install events, so patch 1
        // must be reported once, not again on the fallback boot.
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        SENT_EVENTS.lock().unwrap().clear();
        testing_set_network_hooks(
            |_url, _request| panic!("unexpected patch check"),
            crate::network::UNEXPECTED_DOWNLOAD,
            record_event,
        );

        install_fake_patch(1)?;
        crate::report_launch_start()?;
        crate::report_launch_success()?;

        install_fake_patch(2)?;
        crate::report_launch_start()?;
        crate::report_launch_failure()?;

        crate::report_launch_start()?;
        assert_eq!(super::running_patch()?.map(|p| p.number), Some(1));
        crate::report_launch_success()?;

        let sent: Vec<_> = SENT_EVENTS
            .lock()
            .unwrap()
            .iter()
            .map(|e| (e.identifier.clone(), e.patch_number))
            .collect();
        assert_eq!(
            sent,
            vec![
                (EventType::PatchInstallSuccess, 1),
                (EventType::PatchInstallFailure, 2),
            ]
        );
        assert!(SENT_EVENTS
            .lock()
            .unwrap()
            .iter()
            .all(|e| e.event_id.is_some()));
        with_state(|state| {
            assert!(state.copy_events(10).is_empty());
            Ok(())
        })
    }

    #[serial]
    #[test]
    fn successful_update_cleans_up_download_artifacts() -> anyhow::Result<()> {
        let mut server = mockito::Server::new();
        let download_url = format!("{}/patch/1", server.url());
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch {
                number: 1,
                download_url: Some(download_url.to_string()),
                hash: Some(
                    "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45".to_string(),
                ),
                ..Default::default()
            }),
            rolled_back_patch_numbers: None,
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let _ = server
            .mock("GET", "/patch/1")
            .with_status(200)
            .with_body(
                // Generated by `string_patch "hello world" "hello tests"`
                [
                    40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0,
                    0, 0, 0, 5, 116, 101, 115, 116, 115, 0,
                ],
            )
            .create();
        let _ = server
            .mock("POST", "/api/v1/patches/events")
            .with_status(201)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        let result = super::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        // After successful install, the compressed download bytes are
        // gone (record_install_complete deletes them) and the patch's
        // state.json reads `Installed`.
        let patch_dir = tmp_dir.path().join("patches/1");
        assert!(!tmp_dir.path().join("downloads/1").exists());
        assert!(patch_dir.join("dlc.vmcode").exists());
        let state: crate::cache::lifecycle::PatchState =
            crate::cache::disk_io::read(&patch_dir.join("state.json")).unwrap();
        assert!(matches!(
            state,
            crate::cache::lifecycle::PatchState::Installed { .. }
        ));

        Ok(())
    }

    #[serial]
    #[test]
    fn update_fails_on_download_size_mismatch() -> anyhow::Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        crate::test_utils::write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: Some(Patch::code(1, "http://example.com/patch/1", "abc123")),
                    rolled_back_patch_numbers: None,
                })
            },
            |_url, dest: &Path, _resume, _on_response| {
                // Write 10 bytes but claim the server said 9999.
                let data = vec![0u8; 10];
                std::fs::write(dest, &data)?;
                Ok(crate::network::DownloadResult {
                    total_bytes: 10,
                    content_length: Some(9999),
                })
            },
            |_url, _event| Ok(()),
        );

        let result = super::update(None);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Download size mismatch"),
            "Expected size mismatch error, got: {err}"
        );

        // Server contract violation: the in-progress download was
        // forgotten entirely (uninstall_patch). The next attempt starts
        // fresh.
        assert!(!tmp_dir.path().join("patches/1").exists());

        // Verify a PatchUpdateFailure event was queued.
        with_state(|state| {
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1, "expected one queued event");
            assert_eq!(events[0].identifier, EventType::PatchUpdateFailure);
            assert_eq!(events[0].patch_number, 1);
            let message = events[0].message.as_ref().unwrap();
            assert!(
                message.starts_with("update_failure: patch 1 failed"),
                "unexpected message: {message}"
            );
            assert!(
                message.contains("Download size mismatch"),
                "message should contain error detail: {message}"
            );
            // A size mismatch is a server contract violation, so the event
            // carries the structured `server` category (not baked into message).
            assert_eq!(
                events[0].failure_category.as_deref(),
                Some("server"),
                "expected server category on the failure event"
            );
            Ok(())
        })?;

        Ok(())
    }

    // cspell:ignore outform dgst
    // A throwaway RSA key pair made for these tests (only the public half is
    // kept), as `patch_public_key` expects it: base64 DER `RSAPublicKey`.
    //   openssl genrsa -out k.pem 2048
    //   openssl rsa -in k.pem -RSAPublicKey_out -outform DER | base64
    pub(super) const TEST_PUBLIC_KEY: &str = "MIIBCgKCAQEArCQP+TK07V2b/Oux0AlNIQQ+A4j3dY2A8ITpjrQ+g2x0uv1vTLnX/ykLPwD8LFyS2PupJYUVtG6Djm+UCdoeNCX35+Layveax1dv0p4N/R2Xnhm9DYx/WSbI5HE6hZ4okduTWlkHZXS63WK56vQFHzXkzuQqiMQmcFFv2oDF2lQ/kwHCPqhDYPH5Oy0hILBmu88xQhZUs5DqV/vJz0T+r9PYvYaAvrS1g3v+kwTG7vKUJ1HAm6mZekrUVrdNogbBtPPBVvnhnSWFDPzCZ4mQbWyQfKQVszUOCLS84QPZFgAkAzmeouYfuJnT2sIk6syEk9eVaiYhIdds5nNNZsopYwIDAQAB";
    // Hash of "hello tests", the result of applying `HELLO_TESTS_PATCH`
    // to the base "hello world".
    pub(super) const HELLO_TESTS_HASH: &str =
        "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45";
    // `printf %s $HELLO_TESTS_HASH | openssl dgst -sha256 -sign k.pem | base64`
    pub(super) const HELLO_TESTS_SIGNATURE: &str = "lzJx8h1RT9lgHU+whC15OwDVRRjPNxomt0YwNTAil69J8+SNHzrU204827GzdYy81PZMVvKLLoW6FHlHmz/fzZ+0QkXpPyg+Lln7vBn6rM2BM6F5rwacg9TPCwmQwZC0eF5g3o9of9HdIb/1M69QM8z05JcdohaV42Um7BdHNQZt9W5Td7LuYbBEfyX6q0bO8YlbXNzzyANFudD/OCJLRCiDBkSHHO6+SmQZtUlapRMf2q1/4FAVGclAtc0yfD5pdD0EURECW30UATMGRXluPn+5vf8kqn8o2whu6pvqC0PMQqBLF7MGcz3hdB+wWqERB+NLx+HqpYTpgfhlzAb/pg==";
    // The same key's signature over a different hash (64 zeros), so it fails
    // to verify for `HELLO_TESTS_HASH`.
    const WRONG_MESSAGE_SIGNATURE: &str = "iybpSSyEEpwJ7ta5Tma1R/caW1bnLcijYaVpIBUdH9I7dv75M0ekPXFMpdv3NfYcptOFRhz3Ht9+qd+nCy0+9isOGHyK6piiu9VGv5ScRuk2oP5ZiSRWZTtwzbIKOQ5LysSqFsD1/+GMkzRWCAwpSQu9bD57/uPtZgs6fy0qFp7pZ+1lkXCI/d9MX7657MhdQYlrrPImBUwCTztzyJ9nDVt23xZfSBBteseXCXXhGQ8nS9CYycQSQkLwrG6hTLixO0kOAVDGN9P5mKb1EXKaEao+lSET8nBysmEqTlt40xjOHN19ymtWw5Xr2Gw2yTNDH6AIQNs7mziMDiLX+Jg7CA==";
    // Generated by `string_patch "hello world" "hello tests"`.
    const HELLO_TESTS_PATCH: [u8; 31] = [
        40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0, 0, 0, 0, 5,
        116, 101, 115, 116, 115, 0,
    ];

    // Network hooks are plain `fn`s, so the tests reach them through statics
    // (these tests are `#[serial]`).
    static OFFERED_SIGNATURE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    static DOWNLOADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Initializes the updater with `extra_yaml` and a server offering patch
    /// 1 ("hello world" → "hello tests") signed with `hash_signature`.
    fn init_offering_signature(tmp_dir: &TempDir, extra_yaml: &str, hash_signature: Option<&str>) {
        init_for_testing_with_yaml(tmp_dir, None, extra_yaml);
        let apk_path = tmp_dir.path().join("base.apk");
        crate::test_utils::write_fake_apk(apk_path.to_str().unwrap(), b"hello world");

        *OFFERED_SIGNATURE.lock().unwrap() = hash_signature.map(String::from);
        DOWNLOADS.store(0, std::sync::atomic::Ordering::SeqCst);
        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: Some(Patch {
                        number: 1,
                        hash: Some(HELLO_TESTS_HASH.to_string()),
                        download_url: Some("http://example.com/patch/1".to_string()),
                        hash_signature: OFFERED_SIGNATURE.lock().unwrap().clone(),
                        asset_manifest: None,
                    }),
                    rolled_back_patch_numbers: None,
                })
            },
            |_url, dest: &Path, _resume, _on_response| {
                DOWNLOADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::fs::write(dest, HELLO_TESTS_PATCH)?;
                Ok(crate::network::DownloadResult {
                    total_bytes: HELLO_TESTS_PATCH.len() as u64,
                    content_length: Some(HELLO_TESTS_PATCH.len() as u64),
                })
            },
            |_url, _event| Ok(()),
        );
    }

    fn signing_yaml(mode: &str) -> String {
        format!("\npatch_public_key: {TEST_PUBLIC_KEY}\npatch_verification: {mode}")
    }

    fn assert_installed_and_bootable() -> anyhow::Result<()> {
        super::validate_next_boot_patch()?;
        super::with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })
    }

    /// An unverifiable offer is refused before download, the refused pair is
    /// tombstoned, one `invalid_signature` event is queued, and the next
    /// check skips the same offer quietly.
    fn assert_refused(
        tmp_dir: &TempDir,
        result: anyhow::Result<crate::UpdateStatus>,
        offered: Option<&str>,
        expected_cause: &str,
    ) -> anyhow::Result<()> {
        let err = result.expect_err("an unverifiable patch must not install");
        assert_eq!(
            super::classify_failure(&err),
            super::FailureCategory::InvalidSignature
        );
        assert!(
            format!("{err:#}").contains(expected_cause),
            "unexpected error: {err:#}"
        );
        assert_eq!(DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!tmp_dir.path().join("patches/1/download").exists());
        assert!(!tmp_dir.path().join("patches/1/dlc.vmcode").exists());
        super::with_mut_state(|state| {
            assert_eq!(state.next_boot_patch(), None);
            assert_eq!(
                state.lifecycle_mut().read_state(1),
                Some(crate::cache::lifecycle::PatchState::Bad {
                    reason: super::BadReason::InvalidSignature,
                    hash: Some(HELLO_TESTS_HASH.to_string()),
                    signature: offered.map(String::from),
                    size: None,
                })
            );
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1, "expected one queued event");
            assert_eq!(
                events[0].failure_category.as_deref(),
                Some("invalid_signature")
            );
            Ok(())
        })?;

        // The same offer again is skipped without a new failure event.
        assert_eq!(super::update(None)?, crate::UpdateStatus::UpdateIsBadPatch);
        assert_eq!(DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 0);
        super::with_state(|state| {
            assert!(state
                .copy_events(10)
                .iter()
                .all(|e| e.failure_category.is_none()));
            Ok(())
        })
    }

    #[serial]
    #[test]
    fn signature_is_checked_at_install_in_every_mode() -> anyhow::Result<()> {
        for mode in ["install_only", "strict"] {
            // A valid signature installs, and boots (Strict re-verifies).
            let tmp_dir = TempDir::new().unwrap();
            init_offering_signature(&tmp_dir, &signing_yaml(mode), Some(HELLO_TESTS_SIGNATURE));
            assert_eq!(
                super::update(None)?,
                crate::UpdateStatus::UpdateInstalled,
                "{mode}"
            );
            assert_installed_and_bootable()?;

            for (offered, cause) in [
                (Some(WRONG_MESSAGE_SIGNATURE), "Patch signature is invalid"),
                (None, "Patch signature is missing"),
            ] {
                let tmp_dir = TempDir::new().unwrap();
                init_offering_signature(&tmp_dir, &signing_yaml(mode), offered);
                let result = super::update(None);
                assert_refused(&tmp_dir, result, offered, cause)?;
            }
        }
        Ok(())
    }

    #[serial]
    #[test]
    fn signature_is_ignored_when_signing_is_off() -> anyhow::Result<()> {
        // No `patch_public_key`: whatever the server sends is not checked.
        let tmp_dir = TempDir::new().unwrap();
        init_offering_signature(&tmp_dir, "", Some(WRONG_MESSAGE_SIGNATURE));
        assert_eq!(super::update(None)?, crate::UpdateStatus::UpdateInstalled);
        assert_installed_and_bootable()
    }

    #[serial]
    #[test]
    fn refusal_discards_an_earlier_download_of_the_patch() -> anyhow::Result<()> {
        // A partial download recorded under the genuine signature is on disk
        // when a re-offer arrives with a bad one; the refusal removes it.
        let tmp_dir = TempDir::new().unwrap();
        init_offering_signature(
            &tmp_dir,
            &signing_yaml("install_only"),
            Some(WRONG_MESSAGE_SIGNATURE),
        );
        super::with_mut_state(|state| {
            state.lifecycle_mut().record_download_started(
                1,
                "http://example.com/patch/1",
                HELLO_TESTS_HASH,
                Some(HELLO_TESTS_SIGNATURE),
            )
        })?;
        let partial = tmp_dir.path().join("patches/1/download");
        std::fs::write(&partial, &HELLO_TESTS_PATCH[..10])?;

        let result = super::update(None);
        assert_refused(
            &tmp_dir,
            result,
            Some(WRONG_MESSAGE_SIGNATURE),
            "Patch signature is invalid",
        )
    }

    #[serial]
    #[test]
    fn boot_validation_reports_a_signature_refusal() -> anyhow::Result<()> {
        // Strict mode re-verifies the installed bytes at boot. Bytes changed
        // on disk after install fail it: the patch is dropped and one
        // `invalid_signature` event says why, where before nothing did.
        let tmp_dir = TempDir::new().unwrap();
        init_offering_signature(
            &tmp_dir,
            &signing_yaml("strict"),
            Some(HELLO_TESTS_SIGNATURE),
        );
        assert_eq!(super::update(None)?, crate::UpdateStatus::UpdateInstalled);
        let artifact = tmp_dir.path().join("patches/1/dlc.vmcode");
        let mut bytes = std::fs::read(&artifact)?;
        bytes[0] ^= 0xff;
        std::fs::write(&artifact, bytes)?;
        super::with_mut_state(|state| state.clear_events())?;

        let err = super::validate_next_boot_patch().expect_err("tampered patch must not boot");
        assert_eq!(
            super::classify_failure(&err),
            super::FailureCategory::InvalidSignature
        );
        super::with_mut_state(|state| {
            assert_eq!(state.next_boot_patch(), None);
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1, "expected one queued event");
            assert_eq!(events[0].identifier, EventType::PatchUpdateFailure);
            assert_eq!(events[0].patch_number, 1);
            assert_eq!(
                events[0].failure_category.as_deref(),
                Some("invalid_signature")
            );
            let message = events[0].message.as_deref().unwrap_or_default();
            assert!(
                message.starts_with("boot_validation: patch 1 failed"),
                "{message}"
            );
            Ok(())
        })?;

        // The patch is now known bad, so the next boot validates nothing
        // and reports nothing more.
        super::with_mut_state(|state| state.clear_events())?;
        super::validate_next_boot_patch()?;
        super::with_state(|state| {
            assert!(state.copy_events(10).is_empty());
            Ok(())
        })
    }

    #[serial]
    #[test]
    fn boot_validation_categorizes_other_failures_apart_from_signatures() -> anyhow::Result<()> {
        // A valid patch boots without an event; a truncated one is dropped
        // and reported, but not as a signature refusal.
        let tmp_dir = TempDir::new().unwrap();
        init_offering_signature(
            &tmp_dir,
            &signing_yaml("strict"),
            Some(HELLO_TESTS_SIGNATURE),
        );
        assert_eq!(super::update(None)?, crate::UpdateStatus::UpdateInstalled);
        super::with_mut_state(|state| state.clear_events())?;
        super::validate_next_boot_patch()?;
        super::with_state(|state| {
            assert!(state.copy_events(10).is_empty());
            Ok(())
        })?;

        let artifact = tmp_dir.path().join("patches/1/dlc.vmcode");
        let bytes = std::fs::read(&artifact)?;
        std::fs::write(&artifact, &bytes[..bytes.len() - 1])?;
        assert!(super::validate_next_boot_patch().is_err());
        super::with_state(|state| {
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1, "expected one queued event");
            assert_eq!(events[0].failure_category.as_deref(), Some("unknown"));
            Ok(())
        })
    }

    #[serial]
    #[test]
    fn refused_signature_does_not_block_a_genuine_patch() -> anyhow::Result<()> {
        // Only the refused (hash, signature) pair is tombstoned: the genuine
        // patch 1 offered afterwards installs.
        let tmp_dir = TempDir::new().unwrap();
        init_offering_signature(
            &tmp_dir,
            &signing_yaml("install_only"),
            Some(WRONG_MESSAGE_SIGNATURE),
        );
        assert!(super::update(None).is_err());
        *OFFERED_SIGNATURE.lock().unwrap() = Some(HELLO_TESTS_SIGNATURE.to_string());
        assert_eq!(super::update(None)?, crate::UpdateStatus::UpdateInstalled);
        assert_installed_and_bootable()
    }

    /// Moves patch 1, installed under a valid signature, out of next boot:
    /// patch 1 boots, then a stand-in patch 2 is installed and made next
    /// boot. Patch 1 stays `Installed` as the last booted patch.
    fn install_patch_1_then_move_to_patch_2(tmp_dir: &TempDir) -> anyhow::Result<()> {
        assert_eq!(super::update(None)?, crate::UpdateStatus::UpdateInstalled);
        super::report_launch_start()?;
        super::report_launch_success()?;
        let patch_2 = tmp_dir.path().join("patches/2/dlc.vmcode");
        std::fs::create_dir_all(patch_2.parent().unwrap())?;
        std::fs::write(&patch_2, b"patch 2")?;
        super::with_mut_state(|state| {
            state.lifecycle_mut().write_state(
                2,
                &crate::cache::lifecycle::PatchState::Installed {
                    signature: None,
                    size: 7,
                    has_code_artifact: true,
                },
            )?;
            state.lifecycle_mut().promote_to_next_boot(2, None)?;
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(2));
            Ok(())
        })
    }

    #[serial]
    #[test]
    fn reselect_checks_the_offered_signature() -> anyhow::Result<()> {
        for (offered, cause) in [
            (Some(WRONG_MESSAGE_SIGNATURE), "Patch signature is invalid"),
            (None, "Patch signature is missing"),
        ] {
            let tmp_dir = TempDir::new().unwrap();
            init_offering_signature(
                &tmp_dir,
                &signing_yaml("install_only"),
                Some(HELLO_TESTS_SIGNATURE),
            );
            install_patch_1_then_move_to_patch_2(&tmp_dir)?;

            // Patch 1 is offered again under an unverifiable signature. It is
            // refused without tombstoning or removing the installed patch.
            *OFFERED_SIGNATURE.lock().unwrap() = offered.map(String::from);
            let err = super::update(None).expect_err("an unverifiable offer must not reselect");
            assert_eq!(
                super::classify_failure(&err),
                super::FailureCategory::InvalidSignature
            );
            assert!(
                format!("{err:#}").contains(cause),
                "unexpected error: {err:#}"
            );
            assert!(tmp_dir.path().join("patches/1/dlc.vmcode").exists());
            super::with_mut_state(|state| {
                assert_eq!(state.next_boot_patch().map(|p| p.number), Some(2));
                assert!(matches!(
                    state.lifecycle_mut().read_state(1),
                    Some(crate::cache::lifecycle::PatchState::Installed { .. })
                ));
                Ok(())
            })?;

            // The genuine offer reselects patch 1 without a download.
            *OFFERED_SIGNATURE.lock().unwrap() = Some(HELLO_TESTS_SIGNATURE.to_string());
            assert_eq!(super::update(None)?, crate::UpdateStatus::UpdateInstalled);
            assert_eq!(DOWNLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_installed_and_bootable()?;
        }
        Ok(())
    }

    #[test]
    fn root_cause_first_leaves_a_single_error_alone() {
        let err = anyhow::anyhow!("hash mismatch");
        assert_eq!(super::root_cause_first(&err), "hash mismatch");
    }

    #[test]
    fn root_cause_first_leads_with_the_root_cause() {
        let io = std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "failed to fill whole buffer",
        );
        let err = anyhow::Error::new(io)
            .context("Failed to write to file 'out'")
            .context("Patch application failed. patch_file=10b");
        assert_eq!(
            super::root_cause_first(&err),
            "failed to fill whole buffer; Patch application failed. \
             patch_file=10b: Failed to write to file 'out'"
        );
    }

    #[test]
    fn root_cause_first_drops_a_repeated_cause() {
        let io = std::io::Error::other("failed to fill whole buffer");
        let err = anyhow::Error::new(io)
            .context("Failed to write to file 'out': failed to fill whole buffer")
            .context("Patch application failed.");
        assert_eq!(
            super::root_cause_first(&err),
            "failed to fill whole buffer; Patch application failed.: \
             Failed to write to file 'out'"
        );
    }

    #[test]
    fn root_cause_first_leads_with_the_detail_under_a_tag() {
        let err = anyhow::Error::new(super::UpdateError::CorruptPatch)
            .context("Update rejected: hash mismatch.")
            .context("This app reports version 1.0.0, but the binary is different from the version 1.0.0");
        assert_eq!(
            super::root_cause_first(&err),
            "Update rejected: hash mismatch.; This app reports version 1.0.0, \
             but the binary is different from the version 1.0.0: \
             Downloaded patch was invalid"
        );
    }

    #[serial]
    #[test]
    fn event_error_message_keeps_root_cause_past_truncation() {
        let config = config_with_dirs("/storage", "/code_cache", "/app/libapp.so");
        let io = std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "failed to fill whole buffer",
        );
        let err = anyhow::Error::new(io)
            .context(format!("Patch application failed. {}", "x".repeat(400)));
        let msg = super::event_error_message(&err, &config);
        assert!(msg.len() <= 256, "{msg}");
        assert!(msg.starts_with("failed to fill whole buffer; "), "{msg}");
    }

    #[test]
    fn truncate_error_message_short() {
        let msg = super::truncate_error_message("short error");
        assert_eq!(msg, "short error");
    }

    #[test]
    fn truncate_error_message_long() {
        let long = "x".repeat(300);
        let msg = super::truncate_error_message(&long);
        assert_eq!(msg.len(), 256);
        assert!(msg.ends_with("..."));
    }

    #[test]
    fn truncate_error_message_cuts_on_char_boundary() {
        // 'é' is two bytes, so byte 253 falls inside a character.
        let long = "é".repeat(200);
        assert!(!long.is_char_boundary(253));
        let msg = super::truncate_error_message(&long);
        assert_eq!(msg, format!("{}...", "é".repeat(126)));
    }

    fn config_with_dirs(
        storage: &str,
        code_cache: &str,
        libapp: &str,
    ) -> crate::config::UpdateConfig {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        let mut config = with_config(|config| Ok(config.clone())).unwrap();
        config.storage_dir = std::path::PathBuf::from(storage);
        config.download_dir = std::path::PathBuf::from(code_cache).join("downloads");
        config.libapp_path = std::path::PathBuf::from(libapp);
        config
    }

    // Unix paths are only absolute off Windows.
    #[cfg(not(windows))]
    #[serial]
    #[test]
    fn relativize_paths_replaces_updater_directories() {
        let config = config_with_dirs(
            "/var/mobile/Containers/Data/Application/ABCD-1234/Library/Application Support/shorebird",
            "/var/mobile/Containers/Data/Application/ABCD-1234/Library/Caches",
            "/private/var/containers/Bundle/Application/EF56-7890/Runner.app/Frameworks/App.framework/App",
        );
        let msg = "Failed to read file '/var/mobile/Containers/Data/Application/ABCD-1234/Library/Application Support/shorebird/patches/1/dlc.vmcode': denied; \
            Failed to write to file '/var/mobile/Containers/Data/Application/ABCD-1234/Library/Caches/downloads/1': full; \
            Path: \"/private/var/containers/Bundle/Application/EF56-7890/Runner.app/Frameworks/App.framework/App\"";
        let relative = super::relativize_paths(msg, &config);
        assert_eq!(
            relative,
            "Failed to read file '<storage>/patches/1/dlc.vmcode': denied; \
            Failed to write to file '<code_cache>/downloads/1': full; \
            Path: \"<app>/App\""
        );
        assert!(!relative.contains("ABCD-1234"));
        assert!(!relative.contains("EF56-7890"));
    }

    // Windows paths are only absolute on Windows, which CI runs.
    #[cfg(windows)]
    #[serial]
    #[test]
    fn relativize_paths_replaces_windows_paths() {
        let config = config_with_dirs(
            r"C:\Users\jane.doe\AppData\Roaming\com.example",
            r"C:\Users\jane.doe\AppData\Local\com.example",
            r"C:\Program Files\Example\data\app.so",
        );
        let msg = r#"failed to deserialize from "C:\\Users\\jane.doe\\AppData\\Roaming\\com.example\\state.json"; Failed to read file 'C:\Users\jane.doe\AppData\Local\com.example\downloads\1'; Failed to read file 'C:\Program Files\Example\data\app.so'"#;
        let relative = super::relativize_paths(msg, &config);
        assert_eq!(
            relative,
            r#"failed to deserialize from "<storage>\\state.json"; Failed to read file '<code_cache>\downloads\1'; Failed to read file '<app>\app.so'"#
        );
    }

    #[cfg(not(windows))]
    #[serial]
    #[test]
    fn relativize_paths_replaces_debug_escaped_paths() {
        // Debug escapes a backslash, so the Debug form differs from Display.
        let config = config_with_dirs(r"/home/jane\doe/storage", "/cache", "/app/libapp.so");
        let msg = r#"failed to deserialize from "/home/jane\\doe/storage/state.json"; Failed to read file '/home/jane\doe/storage/patches/1'"#;
        let relative = super::relativize_paths(msg, &config);
        assert_eq!(
            relative,
            r#"failed to deserialize from "<storage>/state.json"; Failed to read file '<storage>/patches/1'"#
        );
    }

    #[serial]
    #[test]
    fn relativize_paths_skips_filesystem_root() {
        let config = config_with_dirs("/", "/", "/libapp.so");
        let msg = "Failed to read file '/patches/1': denied";
        assert_eq!(super::relativize_paths(msg, &config), msg);
    }

    #[serial]
    #[test]
    fn relativize_paths_skips_relative_directories() {
        let config = config_with_dirs(".", "cache", "./libapp.so");
        let msg = "Failed to read file '/data/app.so': x.y";
        assert_eq!(super::relativize_paths(msg, &config), msg);
    }

    #[serial]
    #[test]
    fn update_succeeds_when_content_length_unknown() -> anyhow::Result<()> {
        // When the server doesn't provide Content-Length (content_length: None),
        // the size check should be skipped and the update should proceed.
        let mut server = mockito::Server::new();
        let download_url = format!("{}/patch/1", server.url());
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch {
                number: 1,
                download_url: Some(download_url.to_string()),
                hash: Some(
                    "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45".to_string(),
                ),
                ..Default::default()
            }),
            rolled_back_patch_numbers: None,
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        // Serve without Content-Length by using chunked transfer.
        let _ = server
            .mock("GET", "/patch/1")
            .with_status(200)
            .with_body(
                // Generated by `string_patch "hello world" "hello tests"`
                [
                    40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0,
                    0, 0, 0, 5, 116, 101, 115, 116, 115, 0,
                ],
            )
            .create();
        let _ = server
            .mock("POST", "/api/v1/patches/events")
            .with_status(201)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        crate::test_utils::write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        let result = super::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        Ok(())
    }

    #[serial]
    #[test]
    fn update_resumes_partial_download() -> anyhow::Result<()> {
        // This test verifies that if a partial download + sidecar exist from a
        // prior attempt, the updater sends a Range header to resume.
        let mut server = mockito::Server::new();
        let download_url = format!("{}/patch/1", server.url());
        // Generated by `string_patch "hello world" "hello tests"`
        let patch_bytes: Vec<u8> = vec![
            40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0, 0, 0, 0,
            5, 116, 101, 115, 116, 115, 0,
        ];
        let split_at = 10;
        let first_part = &patch_bytes[..split_at];
        let second_part = &patch_bytes[split_at..];

        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch {
                number: 1,
                download_url: Some(download_url.to_string()),
                hash: Some(
                    "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45".to_string(),
                ),
                ..Default::default()
            }),
            rolled_back_patch_numbers: None,
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(&check_response_body)
            .create();
        // Serve only the remaining bytes with 206 and Content-Range.
        let _ = server
            .mock("GET", "/patch/1")
            .match_header("Range", format!("bytes={split_at}-").as_str())
            .with_status(206)
            .with_header(
                "Content-Range",
                &format!(
                    "bytes {}-{}/{}",
                    split_at,
                    patch_bytes.len() - 1,
                    patch_bytes.len()
                ),
            )
            .with_body(second_part)
            .create();
        let _ = server
            .mock("POST", "/api/v1/patches/events")
            .with_status(201)
            .create();

        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        // Simulate a prior partial download: write the first 10 bytes
        // (in the cache-rooted download dir) and a Downloading
        // state.json (in the persistent state-rooted patch dir) that
        // points at the same URL/hash.
        let patch_dir = tmp_dir.path().join("patches/1");
        fs::create_dir_all(&patch_dir).unwrap();
        let downloads_dir = tmp_dir.path().join("downloads");
        fs::create_dir_all(&downloads_dir).unwrap();
        fs::write(downloads_dir.join("1"), first_part).unwrap();
        crate::cache::disk_io::write(
            &crate::cache::lifecycle::PatchState::Downloading {
                url: download_url.to_string(),
                hash: "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45"
                    .to_string(),
                signature: None,
                expected_size: None,
                validator: None,
            },
            &patch_dir.join("state.json"),
        )
        .unwrap();

        // Run update — should resume from byte 10.
        let result = super::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        // Verify the patched file was written correctly.
        crate::updater::with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().unwrap().number, 1);
            Ok(())
        })?;

        Ok(())
    }

    #[serial]
    #[test]
    fn update_starts_fresh_when_url_changes() -> anyhow::Result<()> {
        let mut server = mockito::Server::new();
        let download_url = format!("{}/patch/1", server.url());
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch {
                number: 1,
                download_url: Some(download_url.to_string()),
                hash: Some(
                    "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45".to_string(),
                ),
                ..Default::default()
            }),
            rolled_back_patch_numbers: None,
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        // Full download (200), no Range header expected since URL changed.
        let _ = server
            .mock("GET", "/patch/1")
            .with_status(200)
            .with_body(
                // Generated by `string_patch "hello world" "hello tests"`
                [
                    40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0,
                    0, 0, 0, 5, 116, 101, 115, 116, 115, 0,
                ],
            )
            .create();
        let _ = server
            .mock("POST", "/api/v1/patches/events")
            .with_status(201)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        // Simulate prior partial download with a DIFFERENT URL.
        let patch_dir = tmp_dir.path().join("patches/1");
        fs::create_dir_all(&patch_dir).unwrap();
        let downloads_dir = tmp_dir.path().join("downloads");
        fs::create_dir_all(&downloads_dir).unwrap();
        fs::write(downloads_dir.join("1"), b"stale data from old url").unwrap();
        crate::cache::disk_io::write(
            &crate::cache::lifecycle::PatchState::Downloading {
                url: "http://old-cdn.example.com/patch/1".to_string(),
                hash: "hash_old".to_string(),
                signature: None,
                expected_size: None,
                validator: None,
            },
            &patch_dir.join("state.json"),
        )
        .unwrap();

        let result = super::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        Ok(())
    }

    #[serial]
    #[test]
    fn no_config_lock_contention_when_waiting_for_patch_check() {
        static mut HAS_FINISHED_CONFIG: bool = false;

        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        // Set up the network hooks to sleep for 10 seconds on a patch check request
        let hooks = NetworkHooks {
            patch_check_request_fn: |_url, _request| {
                let patch_check_delay = std::time::Duration::from_secs(1);
                std::thread::sleep(patch_check_delay);

                // If we've obtained and released the config lock, this test has passed.
                if unsafe { HAS_FINISHED_CONFIG } {
                    return Ok(PatchCheckResponse {
                        patch_available: false,
                        patch: None,
                        rolled_back_patch_numbers: None,
                    });
                }

                // If we have not yet finished with the config lock, this test has failed.
                unreachable!("If the test has not terminated before this, set_config is likely being blocked by a patch check request, which should not happen");
            },
            download_to_path_fn: |_url, _dest: &Path, _resume, _on_response| {
                Ok(crate::network::DownloadResult {
                    total_bytes: 0,
                    content_length: None,
                })
            },
            report_event_fn: |_url, _event| Ok(()),
            report_crash_fn: crate::network::report_crash_default,
        };

        testing_set_network_hooks(
            hooks.patch_check_request_fn,
            hooks.download_to_path_fn,
            hooks.report_event_fn,
        );

        // Invoke check_for_update to kick off a patch check request
        let _ = std::thread::spawn(|| crate::check_for_downloadable_update(None));

        // Call with_config to get the config lock. This should complete before the patch check request is resolved.
        let config_thread = std::thread::spawn(|| with_config(|_| Ok(())));

        assert!(config_thread.join().is_ok());

        unsafe { HAS_FINISHED_CONFIG = true };

        // Don't wait for the patch check thread. This test should finish more or less immediately
        // if with_config isn't waiting for the patch check thread. If it is waiting, this test will
        // take patch_check_delay (defined above) to complete and fail due to the unreachable!() in
        // the patch check callback.
    }
}

#[cfg(test)]
mod rollback_tests {
    use anyhow::Result;
    use serial_test::serial;
    use tempfile::TempDir;

    use crate::{
        network::PatchCheckResponse,
        test_utils::{install_fake_patch, write_fake_apk},
    };

    use super::{
        report_launch_start, report_launch_success, tests::init_for_testing, with_mut_state, Patch,
    };

    #[serial]
    #[test]
    fn check_for_update_does_not_overwrite_good_next_patch() -> Result<()> {
        // Reported in https://discord.com/channels/1030243211995791380/1446453671414992977

        // Scenario:
        // - Patch 1 is installed
        // - Patches 2 and 3 are rolled back
        // - Patch 4 is live and available to download

        // Checking for a downloadable update sets the next boot patch to the latest booted, even
        // though the next boot patch is not rolled back.

        let mut server = mockito::Server::new();
        let download_url = format!("{}/patch/4", server.url());
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch {
                number: 4,
                hash: Some(
                    "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45".to_string(),
                ),
                download_url: Some(download_url.to_string()),
                ..Default::default()
            }),
            rolled_back_patch_numbers: Some(vec![3, 2]),
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let _ = server
            .mock("POST", "/api/v1/patches/events")
            .with_status(201)
            .create();
        let _ = server
            .mock("GET", "/patch/4")
            .with_status(200)
            .with_body(
                // Generated by `string_patch "hello world" "hello tests"`
                [
                    40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0,
                    0, 0, 0, 5, 116, 101, 115, 116, 115, 0,
                ],
            )
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        install_fake_patch(1)?;

        report_launch_start()?;
        report_launch_success()?;

        let mut staging_update_check_result = crate::check_for_downloadable_update(None)?;
        assert!(staging_update_check_result);

        let stable_update_result: crate::UpdateStatus = crate::update(None)?;
        assert_eq!(stable_update_result, crate::UpdateStatus::UpdateInstalled);

        with_mut_state(|state| {
            let next_boot_patch = state.next_boot_patch();
            println!("next_boot_patch after update: {:?}", next_boot_patch);
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(4));
            Ok(())
        })?;

        staging_update_check_result = crate::check_for_downloadable_update(None)?;
        assert!(!staging_update_check_result);

        with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(4));
            Ok(())
        })?;

        Ok(())
    }

    #[serial]
    #[test]
    fn does_not_roll_back_when_rolled_back_patches_is_empty() -> Result<()> {
        let mut server = mockito::Server::new();
        let check_response = PatchCheckResponse {
            patch_available: false,
            patch: None,
            rolled_back_patch_numbers: Some(vec![]),
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        install_fake_patch(1)?;
        report_launch_start()?;
        report_launch_success()?;

        with_mut_state(|state| {
            assert_eq!(
                state.last_successfully_booted_patch().map(|p| p.number),
                Some(1)
            );
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        let update_result = crate::update(None);
        assert_eq!(update_result.unwrap(), crate::UpdateStatus::NoUpdate);

        Ok(())
    }

    /// If the next_boot_patch is rolled back, the updater should roll back to the release version
    /// if no other patches are available on disk.
    #[serial]
    #[test]
    fn rolls_back_from_current_patch_to_release() -> Result<()> {
        let mut server = mockito::Server::new();
        let check_response = PatchCheckResponse {
            patch_available: false,
            patch: None,
            rolled_back_patch_numbers: Some(vec![1]),
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        install_fake_patch(1)?;
        report_launch_start()?;
        report_launch_success()?;

        with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        crate::update(None)?;

        with_mut_state(|state| {
            assert!(state.next_boot_patch().is_none());
            Ok(())
        })?;

        Ok(())
    }

    /// If an older patch is provided by the patch check response, verify that we uninstall the
    /// rolled back patch and install the older patch specified by the patch check response.
    #[serial]
    #[test]
    fn rolls_back_to_previous_patch() -> Result<()> {
        let mut server = mockito::Server::new();
        let download_url = format!("{}/patch/1", server.url());
        let check_response = PatchCheckResponse {
            patch_available: true,
            patch: Some(Patch {
                number: 1,
                download_url: Some(download_url.to_string()),
                // Generated by `string_patch "hello world" "hello tests"`
                hash: Some(
                    "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45".to_string(),
                ),
                ..Default::default()
            }),
            rolled_back_patch_numbers: Some(vec![2]),
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        let _ = server
            .mock("GET", "/patch/1")
            .with_status(200)
            .with_body(
                // Generated by `string_patch "hello world" "hello tests"`
                [
                    40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0,
                    0, 0, 0, 5, 116, 101, 115, 116, 115, 0,
                ],
            )
            .create();
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        // Install the base apk to allow the "downloaded" patch 1 to successfully inflate and install.
        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        // Install patch 2, pretend we're starting to boot from it, but don't report success or failure
        // to ensure we still have patch 1 on disk.
        install_fake_patch(2)?;
        report_launch_start()?;
        report_launch_success()?;

        with_mut_state(|state| {
            assert_eq!(
                state.last_successfully_booted_patch().map(|p| p.number),
                Some(2)
            );
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(2));
            Ok(())
        })?;

        let update_result = crate::update(None);
        assert_eq!(update_result.unwrap(), crate::UpdateStatus::UpdateInstalled);

        with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        Ok(())
    }
}

#[cfg(test)]
mod check_for_downloadable_update_tests {
    use std::vec;

    use anyhow::Result;
    use serial_test::serial;
    use tempfile::TempDir;

    use crate::{
        network::PatchCheckResponse, report_launch_failure, report_launch_start,
        report_launch_success, test_utils::install_fake_patch, updater::tests::init_for_testing,
        with_mut_state,
    };

    use super::Patch;

    fn mock_server(
        available_patch_number: Option<usize>,
        rolled_back_patch_numbers: Option<Vec<usize>>,
    ) -> mockito::ServerGuard {
        let mut server = mockito::Server::new();
        let check_response = PatchCheckResponse {
            patch_available: available_patch_number.is_some(),
            patch: available_patch_number.map(|number| Patch::code(number, "download_url", "#")),
            rolled_back_patch_numbers,
        };
        let check_response_body = serde_json::to_string(&check_response).unwrap();
        let _ = server
            .mock("POST", "/api/v1/patches/check")
            .with_status(200)
            .with_body(check_response_body)
            .create();
        server
    }

    #[serial]
    #[test]
    fn returns_false_if_no_patch_is_available() -> Result<()> {
        let server = mock_server(None, None);
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let is_update_available = crate::check_for_downloadable_update(None)?;
        assert!(!is_update_available);

        Ok(())
    }

    #[serial]
    #[test]
    fn returns_false_if_patch_is_already_installed() -> Result<()> {
        let patch_number = 1;
        let server = mock_server(Some(patch_number), None);
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        install_fake_patch(patch_number)?;

        let is_update_available = crate::check_for_downloadable_update(None)?;
        assert!(!is_update_available);

        Ok(())
    }

    #[serial]
    #[test]
    fn returns_false_if_patch_is_known_bad() -> Result<()> {
        let patch_number = 1;
        let server = mock_server(Some(patch_number), None);
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        install_fake_patch(patch_number)?;
        report_launch_start()?;
        report_launch_failure()?;

        let is_update_available = crate::check_for_downloadable_update(None)?;
        assert!(!is_update_available);

        Ok(())
    }

    #[serial]
    #[test]
    fn returns_true_if_patch_has_no_issues() -> Result<()> {
        let patch_number = 1;
        let server = mock_server(Some(patch_number), None);
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        let is_update_available = crate::check_for_downloadable_update(None)?;
        assert!(is_update_available);

        Ok(())
    }

    #[serial]
    #[test]
    fn rolls_back_patches_if_needed() -> Result<()> {
        let patch_number = 1;
        let server = mock_server(None, Some(vec![patch_number]));
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, Some(&server.url()));

        install_fake_patch(patch_number)?;
        report_launch_start()?;
        report_launch_success()?;

        with_mut_state(|state| {
            assert_eq!(
                state.next_boot_patch().map(|p| p.number),
                Some(patch_number)
            );
            Ok(())
        })?;

        let is_update_available = crate::check_for_downloadable_update(None)?;
        assert!(!is_update_available);

        with_mut_state(|state| {
            assert!(state.next_boot_patch().map(|p| p.number).is_none());
            Ok(())
        })?;

        Ok(())
    }
}

/// Tests for state corruption and crash recovery scenarios.
///
/// These test what happens when the updater encounters corrupt or missing
/// state files — the most important "fail-open" safety net.
#[cfg(test)]
mod state_recovery_tests {
    use anyhow::Result;
    use serial_test::serial;
    use tempfile::TempDir;

    use crate::{
        report_launch_start, report_launch_success, test_utils::install_fake_patch,
        updater::tests::init_for_testing, with_mut_state, with_state,
    };

    /// When patches_state.json is corrupt, PatchManager should fall back to
    /// default (empty) state. The updater should still function — no panic,
    /// no boot from stale patch.
    #[serial]
    #[test]
    fn corrupt_patches_state_resets_to_empty() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        // Install a patch and successfully boot it.
        install_fake_patch(1)?;
        report_launch_start()?;
        report_launch_success()?;

        with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        // Corrupt the pointers.json file.
        let pointers_path = tmp_dir.path().join("pointers.json");
        assert!(
            pointers_path.exists(),
            "pointers.json should exist before we corrupt it"
        );
        std::fs::write(&pointers_path, "{{{{not json at all")?;

        // Reinitialize — should recover gracefully.
        init_for_testing(&tmp_dir, None);

        with_mut_state(|state| {
            // Corrupt pointers means we lose knowledge of which patch
            // to boot.
            assert!(
                state.next_boot_patch().is_none(),
                "Expected no next_boot_patch after state corruption"
            );
            Ok(())
        })?;

        Ok(())
    }

    /// When pointers.json is deleted but patch artifacts remain on disk,
    /// the updater should not try to boot from orphaned artifacts.
    #[serial]
    #[test]
    fn missing_patches_state_with_artifacts_on_disk() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        install_fake_patch(1)?;
        report_launch_start()?;
        report_launch_success()?;

        // Delete pointers.json but leave per-patch artifacts.
        let pointers_path = tmp_dir.path().join("pointers.json");
        std::fs::remove_file(&pointers_path)?;

        // Reinitialize.
        init_for_testing(&tmp_dir, None);

        with_mut_state(|state| {
            // Without pointers, we shouldn't boot from any patch.
            assert!(state.next_boot_patch().is_none());
            assert!(state.last_successfully_booted_patch().is_none());
            Ok(())
        })?;

        Ok(())
    }

    /// When state.json (updater state) is truncated/empty, the updater should
    /// create fresh state with a new client_id rather than crash.
    #[serial]
    #[test]
    fn truncated_state_json_creates_fresh_state() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let original_client_id = with_state(|state| {
            assert!(
                state.copy_events(10).is_empty(),
                "fresh install should not queue a regeneration event"
            );
            Ok(state.client_id())
        })?;
        assert!(!original_client_id.is_empty());

        // Truncate state.json to empty.
        let state_path = tmp_dir.path().join("state.json");
        assert!(
            state_path.exists(),
            "state.json should exist before we truncate it"
        );
        std::fs::write(&state_path, "")?;

        // Reinitialize.
        init_for_testing(&tmp_dir, None);

        let (new_client_id, events) =
            with_state(|state| Ok((state.client_id(), state.copy_events(10))))?;
        // A fresh state should have a new client_id (the old one was lost
        // along with the truncated file).
        assert!(!new_client_id.is_empty());
        assert_ne!(
            original_client_id, new_client_id,
            "Truncated state.json should generate a new client_id"
        );
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].identifier,
            crate::events::EventType::UpdaterDiagnostic
        );
        assert_eq!(events[0].kind.as_deref(), Some("client_id_regenerated"));
        assert_eq!(events[0].failure_category, None);
        assert_eq!(
            events[0].message.as_deref(),
            Some("client_id_regenerated: reason=corrupt_state")
        );

        Ok(())
    }

    /// Simulates a crash during boot: currently_booting_patch is set in state
    /// but the patch artifact has been deleted from disk. The updater should
    /// mark it as bad and not try to boot from it.
    #[serial]
    #[test]
    fn crash_during_boot_with_missing_artifact() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        install_fake_patch(1)?;
        // Start booting — sets currently_booting_patch.
        report_launch_start()?;

        with_state(|state| {
            assert_eq!(state.currently_booting_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        // Simulate crash: delete the patch artifact but leave state intact.
        let patches_dir = tmp_dir.path().join("patches");
        assert!(
            patches_dir.exists(),
            "patches directory should exist before we delete it"
        );
        std::fs::remove_dir_all(&patches_dir)?;

        // Reinitialize — simulates process restart after crash.
        // Crash recovery happens during init.
        init_for_testing(&tmp_dir, None);

        with_mut_state(|state| {
            // The patch should be marked as bad (crash recovery detected it).
            assert!(state.is_known_bad_patch(1));
            // And there should be no next boot patch.
            assert!(state.next_boot_patch().is_none());
            Ok(())
        })?;

        Ok(())
    }

    /// After a crash during boot, the updater should queue a PatchInstallFailure
    /// event to report to the server on next update.
    #[serial]
    #[test]
    fn crash_during_boot_queues_failure_event() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        install_fake_patch(1)?;
        report_launch_start()?;
        // Don't call report_launch_success — simulate crash.

        // Reinitialize.
        init_for_testing(&tmp_dir, None);

        with_state(|state| {
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].identifier,
                crate::events::EventType::PatchInstallFailure
            );
            assert_eq!(events[0].patch_number, 1);
            let message = events[0].message.as_ref().unwrap();
            assert!(
                message.starts_with("crash_recovery: patch 1 failed to boot"),
                "unexpected message: {message}"
            );
            assert!(
                message.contains("detected_at="),
                "message should include detection time: {message}"
            );
            assert!(
                message.contains("boot_started_at="),
                "message should include boot start time: {message}"
            );
            assert!(
                message.contains("file_ok="),
                "message should include file status: {message}"
            );
            Ok(())
        })?;

        Ok(())
    }

    /// Crash recovery when the patch file was deleted before recovery runs.
    /// The message should report file_ok=false,file_missing.
    #[serial]
    #[test]
    fn crash_recovery_with_missing_file() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        install_fake_patch(1)?;
        report_launch_start()?;

        // Delete the patch artifact to simulate file going missing.
        let patches_dir = tmp_dir.path().join("patches");
        std::fs::remove_dir_all(&patches_dir)?;

        // Reinitialize — triggers crash recovery.
        init_for_testing(&tmp_dir, None);

        with_state(|state| {
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1);
            let message = events[0].message.as_ref().unwrap();
            assert!(
                message.contains("file_ok=false,file_missing"),
                "expected file_missing in message: {message}"
            );
            Ok(())
        })?;

        Ok(())
    }

    /// Crash recovery when boot_started_at is not set (old state file format).
    /// The boot_started_at field should be omitted from the message entirely.
    #[serial]
    #[test]
    fn crash_recovery_without_boot_timestamp() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        install_fake_patch(1)?;
        report_launch_start()?;

        // Manually clear boot_started_at from the pointers file to
        // simulate an old state format that doesn't have this field.
        let pointers_path = tmp_dir.path().join("pointers.json");
        let json = std::fs::read_to_string(&pointers_path)?;
        let mut value: serde_json::Value = serde_json::from_str(&json)?;
        value.as_object_mut().unwrap().remove("boot_started_at");
        std::fs::write(&pointers_path, serde_json::to_string(&value)?)?;

        // Reinitialize — triggers crash recovery.
        init_for_testing(&tmp_dir, None);

        with_state(|state| {
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1);
            let message = events[0].message.as_ref().unwrap();
            assert!(
                !message.contains("boot_started_at"),
                "expected boot_started_at to be omitted from message: {message}"
            );
            Ok(())
        })?;

        Ok(())
    }

    /// An engine built and never run: the process ends after paused, and
    /// the patch is not blamed.
    #[serial]
    #[test]
    fn death_after_paused_keeps_patch() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        install_fake_patch(1)?;
        report_launch_start()?;
        crate::report_launch_paused()?;

        init_for_testing(&tmp_dir, None);

        with_mut_state(|state| {
            assert!(!state.is_known_bad_patch(1));
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            assert!(state.copy_events(10).is_empty());
            Ok(())
        })
    }

    /// Without a patch, paused and resumed arm nothing.
    #[serial]
    #[test]
    fn paused_and_resumed_without_patch_arm_nothing() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        report_launch_start()?;
        // Taking the state lock would recreate this: without a running
        // patch, paused and resumed don't even load the state.
        let lock = tmp_dir.path().join("state.lock");
        std::fs::remove_file(&lock)?;
        crate::report_launch_paused()?;
        crate::report_launch_resumed()?;
        assert!(!lock.exists());

        with_mut_state(|state| {
            assert!(state.currently_booting_patch().is_none());
            Ok(())
        })
    }

    /// Once success is reported, a late resumed arms nothing: no later
    /// report would clear it, and the next death of any kind would mark a
    /// good patch Bad.
    #[serial]
    #[test]
    fn resumed_after_success_arms_nothing() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        install_fake_patch(1)?;
        report_launch_start()?;
        crate::report_launch_paused()?;
        crate::report_launch_resumed()?;
        report_launch_success()?;
        crate::updater::testing_wait_for_event_flushes();

        crate::report_launch_resumed()?;

        with_mut_state(|state| {
            assert!(state.currently_booting_patch().is_none());
            Ok(())
        })?;
        init_for_testing(&tmp_dir, None);
        with_mut_state(|state| {
            assert!(!state.is_known_bad_patch(1));
            Ok(())
        })
    }

    /// Between paused and resumed nothing is armed, so a failure reported
    /// there errs and blames no patch. The engine reports a failed root
    /// isolate launch only after resumed.
    #[serial]
    #[test]
    fn failure_while_paused_errs_and_keeps_patch() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        install_fake_patch(1)?;
        report_launch_start()?;
        crate::report_launch_paused()?;

        assert!(crate::report_launch_failure().is_err());

        with_mut_state(|state| {
            assert!(!state.is_known_bad_patch(1));
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })
    }

    /// A root isolate that fails to launch after resumed marks the patch
    /// Bad and falls back to the release.
    #[serial]
    #[test]
    fn failure_after_resumed_marks_patch_bad() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        install_fake_patch(1)?;
        report_launch_start()?;
        crate::report_launch_paused()?;
        crate::report_launch_resumed()?;

        crate::report_launch_failure()?;

        with_mut_state(|state| {
            assert!(state.is_known_bad_patch(1));
            assert!(state.currently_booting_patch().is_none());
            assert!(state.next_boot_patch().is_none());
            Ok(())
        })
    }

    /// A death after resumed, before success, marks the patch Bad on the
    /// next init, as a death before success always has.
    #[serial]
    #[test]
    fn death_after_resumed_marks_patch_bad() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        install_fake_patch(1)?;
        report_launch_start()?;
        crate::report_launch_paused()?;
        crate::report_launch_resumed()?;

        init_for_testing(&tmp_dir, None);

        with_mut_state(|state| {
            assert!(state.is_known_bad_patch(1));
            assert!(state.next_boot_patch().is_none());
            Ok(())
        })
    }

    /// The full sequence promotes the patch and reports one install.
    #[serial]
    #[test]
    fn start_paused_resumed_success_promotes_patch() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        install_fake_patch(1)?;
        report_launch_start()?;
        crate::report_launch_paused()?;
        crate::report_launch_resumed()?;
        report_launch_success()?;
        crate::updater::testing_wait_for_event_flushes();

        with_mut_state(|state| {
            assert_eq!(
                state.last_successfully_booted_patch().map(|p| p.number),
                Some(1)
            );
            assert!(state.currently_booting_patch().is_none());
            Ok(())
        })
    }

    /// After a reported failure the process runs the release: paused and
    /// resumed from a later engine arm nothing.
    #[serial]
    #[test]
    fn paused_and_resumed_after_failure_arm_nothing() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        install_fake_patch(1)?;
        report_launch_start()?;
        crate::report_launch_failure()?;
        crate::report_launch_paused()?;
        crate::report_launch_resumed()?;

        with_mut_state(|state| {
            assert!(state.currently_booting_patch().is_none());
            Ok(())
        })
    }

    /// Before init nothing is running: paused and resumed are no-ops rather
    /// than errors or panics.
    #[serial]
    #[test]
    fn paused_and_resumed_before_init_are_no_ops() {
        crate::updater::testing_reset_config();
        assert!(crate::report_launch_paused().is_ok());
        assert!(crate::report_launch_resumed().is_ok());
    }

    /// Add-to-app engines paused before running Dart disarm crash capture on
    /// both patched and base-release launches, and re-arm it on resume.
    #[serial]
    #[test]
    fn crash_reporting_disarms_while_launch_paused_and_rearms_on_resume() -> Result<()> {
        for with_patch in [false, true] {
            let tmp_dir = TempDir::new().unwrap();
            crate::updater::tests::init_for_testing_with_yaml(
                &tmp_dir,
                None,
                "\ncrash_reporting: true",
            );
            if with_patch {
                install_fake_patch(1)?;
            }
            assert!(crate::crash_reporting::is_armed());

            report_launch_start()?;
            crate::report_launch_paused()?;
            assert!(!crate::crash_reporting::is_armed());

            crate::crash_reporting::report_crash_from_c_api(
                55,
                0,
                1,
                &[crate::crash_reporting::CrashImageKind::Release as u8],
                &[0x200],
            );
            assert!(!crate::crash_reporting::pending_crash_path(tmp_dir.path()).exists());

            crate::report_launch_resumed()?;
            assert!(crate::crash_reporting::is_armed());

            crate::crash_reporting::report_crash_from_c_api(
                55,
                0,
                1,
                &[crate::crash_reporting::CrashImageKind::Release as u8],
                &[0x200],
            );
            let rec = crate::crash_reporting::take_pending_crash(tmp_dir.path())
                .expect("crash after resume should persist");
            assert_eq!(rec.patch_number, u32::from(with_patch));

            report_launch_success()?;
            crate::updater::testing_wait_for_event_flushes();
            // A later paused call after launch outcome does not disarm an
            // already-running process.
            crate::report_launch_paused()?;
            assert!(crate::crash_reporting::is_armed());
        }
        Ok(())
    }

    /// When crash_reporting is omitted (default false), pause/resume leaves
    /// crash capture disarmed.
    #[serial]
    #[test]
    fn crash_reporting_disabled_stays_disarmed_across_pause_and_resume() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        assert!(!crate::crash_reporting::is_armed());

        report_launch_start()?;
        crate::report_launch_paused()?;
        assert!(!crate::crash_reporting::is_armed());

        crate::report_launch_resumed()?;
        assert!(!crate::crash_reporting::is_armed());
        Ok(())
    }

    /// When a newer patch crashes during boot, it should be marked bad.
    /// The previously-good patch (patch 1) was booted successfully before
    /// patch 2 was installed, so crash recovery should mark only patch 2 bad.
    #[serial]
    #[test]
    fn crash_on_newer_patch_marks_it_bad() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        // Install patch 1, boot it successfully.
        install_fake_patch(1)?;
        report_launch_start()?;
        report_launch_success()?;

        // Install patch 2 (newer), start booting it.
        install_fake_patch(2)?;
        report_launch_start()?;
        // Crash — don't report success.

        // Reinitialize: crash recovery marks patch 2 as bad.
        init_for_testing(&tmp_dir, None);

        with_mut_state(|state| {
            assert!(
                state.is_known_bad_patch(2),
                "Patch 2 should be marked bad after crash"
            );
            assert!(
                !state.is_known_bad_patch(1),
                "Patch 1 should not be marked bad — it booted successfully"
            );
            Ok(())
        })?;

        Ok(())
    }

    /// Verify that load_or_new_on_error preserves client_id even when
    /// patches_state.json is corrupt. The client_id lives in state.json,
    /// not patches_state.json.
    #[serial]
    #[test]
    fn corrupt_patches_state_preserves_client_id() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let original_client_id = with_state(|state| Ok(state.client_id()))?;

        // Install a patch so pointers.json gets written (it's lazy
        // otherwise — load_or_default doesn't write a file until a
        // pointer is set).
        install_fake_patch(1)?;

        // Corrupt pointers.json only.
        let pointers_path = tmp_dir.path().join("pointers.json");
        assert!(
            pointers_path.exists(),
            "pointers.json should exist before we corrupt it"
        );
        std::fs::write(&pointers_path, "corrupt")?;

        // Reinitialize — state.json is fine, so client_id should survive.
        init_for_testing(&tmp_dir, None);

        let preserved_client_id = with_state(|state| Ok(state.client_id()))?;
        assert_eq!(original_client_id, preserved_client_id);

        Ok(())
    }
}

/// Tests for download validation and error handling during the update flow.
#[cfg(test)]
mod download_validation_tests {
    use anyhow::Result;
    use serial_test::serial;
    use std::path::Path;
    use tempfile::TempDir;

    use crate::{
        network::{testing_set_network_hooks, DownloadResult, PatchCheckResponse},
        test_utils::write_fake_apk,
        updater::tests::init_for_testing,
        with_mut_state, Patch,
    };

    /// When the download hook returns an error, update() should propagate
    /// the error and not leave the updater in a broken state.
    #[serial]
    #[test]
    fn download_failure_propagates_error() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: Some(Patch::code(1, "http://example.com/patch/1", "abc123")),
                    rolled_back_patch_numbers: None,
                })
            },
            |_url, _dest: &Path, _resume, _on_response| {
                anyhow::bail!("Network connection lost");
            },
            |_url, _event| Ok(()),
        );

        let result = crate::update(None);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Network connection lost"),);

        // Updater should still be functional — can try again.
        with_mut_state(|state| {
            assert!(state.next_boot_patch().is_none());
            Ok(())
        })?;

        Ok(())
    }

    /// When the download reports 0 bytes written (empty file), the inflate
    /// step should fail and the update should not succeed.
    #[serial]
    #[test]
    fn empty_download_fails_gracefully() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: Some(Patch::code(1, "http://example.com/patch/1", "abc123")),
                    rolled_back_patch_numbers: None,
                })
            },
            |_url, dest: &Path, _resume, _on_response| {
                // Write an empty file.
                std::fs::write(dest, b"")?;
                Ok(DownloadResult {
                    total_bytes: 0,
                    content_length: Some(0),
                })
            },
            |_url, _event| Ok(()),
        );

        let result = crate::update(None);
        // Should fail during validation (empty file check), not panic.
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("empty"),
            "Expected 'empty' in error, got: {err}"
        );

        Ok(())
    }

    /// When the download writes garbage (not zstd), inflate should fail
    /// with a clear error rather than panicking.
    #[serial]
    #[test]
    fn non_zstd_download_fails_with_clear_error() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: Some(Patch::code(1, "http://example.com/patch/1", "abc123")),
                    rolled_back_patch_numbers: None,
                })
            },
            |_url, dest: &Path, _resume, _on_response| {
                // Write non-zstd data.
                std::fs::write(dest, b"this is definitely not zstd compressed data!!")?;
                Ok(DownloadResult {
                    total_bytes: 45,
                    content_length: Some(45),
                })
            },
            |_url, _event| Ok(()),
        );

        let result = crate::update(None);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("valid zstd magic bytes"),
            "Expected zstd validation error, got: {err}"
        );

        Ok(())
    }

    /// When the server says patch_available=true but patch is None,
    /// update() should return BadServerResponse error.
    #[serial]
    #[test]
    fn patch_available_but_no_patch_object() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: None, // Server says available but doesn't provide patch.
                    rolled_back_patch_numbers: None,
                })
            },
            |_url, _dest: &Path, _resume, _on_response| {
                panic!("Should not attempt download");
            },
            |_url, _event| Ok(()),
        );

        let result = crate::update(None);
        assert!(result.is_err());
        let err = result
            .unwrap_err()
            .downcast::<crate::UpdateError>()
            .unwrap();
        assert_eq!(err, crate::UpdateError::BadServerResponse);

        Ok(())
    }

    /// When the patch check request itself fails, update() should return
    /// an error without touching any state.
    #[serial]
    #[test]
    fn patch_check_network_failure() -> Result<()> {
        use crate::test_utils::install_fake_patch;

        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        install_fake_patch(1)?;

        testing_set_network_hooks(
            |_url, _request| {
                anyhow::bail!("DNS resolution failed");
            },
            |_url, _dest: &Path, _resume, _on_response| {
                panic!("Should not attempt download");
            },
            |_url, _event| Ok(()),
        );

        let result = crate::update(None);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("DNS resolution failed"),);

        // Existing patch should still be intact.
        with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        Ok(())
    }
}

/// Tests for roll_back_patches_if_needed, exercising the rollback path directly.
#[cfg(test)]
mod rollback_unit_tests {
    use anyhow::Result;
    use serial_test::serial;
    use tempfile::TempDir;

    use crate::{
        network::{testing_set_network_hooks, PatchCheckResponse, UNEXPECTED_DOWNLOAD},
        report_launch_start, report_launch_success,
        test_utils::install_fake_patch,
        updater::tests::init_for_testing,
        with_mut_state,
    };

    /// Rolling back a patch that was never installed should not error.
    #[serial]
    #[test]
    fn rollback_nonexistent_patch_is_noop() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: false,
                    patch: None,
                    rolled_back_patch_numbers: Some(vec![99]),
                })
            },
            UNEXPECTED_DOWNLOAD,
            |_url, _event| Ok(()),
        );

        // Should not error even though patch 99 was never installed.
        let result = crate::update(None)?;
        assert_eq!(result, crate::UpdateStatus::NoUpdate);

        Ok(())
    }

    // Note: single-patch rollback is already covered by
    // rollback_tests::rolls_back_from_current_patch_to_release.

    /// Rolling back multiple patches at once should clear all of them.
    #[serial]
    #[test]
    fn rollback_multiple_patches() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        // Install patch 1, boot successfully.
        install_fake_patch(1)?;
        report_launch_start()?;
        report_launch_success()?;

        // Install patch 2 on top.
        install_fake_patch(2)?;

        with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(2));
            Ok(())
        })?;

        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: false,
                    patch: None,
                    // Roll back both patches.
                    rolled_back_patch_numbers: Some(vec![1, 2]),
                })
            },
            UNEXPECTED_DOWNLOAD,
            |_url, _event| Ok(()),
        );

        crate::update(None)?;

        with_mut_state(|state| {
            assert!(
                state.next_boot_patch().is_none(),
                "All patches rolled back — should fall back to base"
            );
            Ok(())
        })?;

        Ok(())
    }
}

/// Tests for download resume edge cases — the interaction between sidecar
/// state, partial files, and the server's Range support.
#[cfg(test)]
mod resume_edge_case_tests {
    use anyhow::Result;
    use serial_test::serial;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    use crate::{
        network::{testing_set_network_hooks, DownloadResult, PatchCheckResponse},
        test_utils::write_fake_apk,
        updater::tests::init_for_testing,
        with_mut_state, Patch,
    };

    // The known-good patch bytes: `string_patch "hello world" "hello tests"`.
    pub(super) const PATCH_BYTES: [u8; 31] = [
        40, 181, 47, 253, 0, 128, 177, 0, 0, 223, 177, 0, 0, 0, 16, 0, 0, 6, 0, 0, 0, 0, 0, 0, 5,
        116, 101, 115, 116, 115, 0,
    ];
    pub(super) const PATCH_HASH: &str =
        "bb8f1d041a5cdc259055afe9617136799543e0a7a86f86db82f8c1fadbd8cc45";

    /// Helper: set up network hooks with a patch check returning patch 1,
    /// and a custom download function.
    fn setup_hooks_with_download(download_fn: crate::network::DownloadToPathFn) {
        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: Some(Patch::code(1, "http://example.com/patch/1", PATCH_HASH)),
                    rolled_back_patch_numbers: None,
                })
            },
            download_fn,
            |_url, _event| Ok(()),
        );
    }

    // Way in #4: every byte is on disk but writing `Downloaded` fails (here
    // a read-only state directory; disk full does the same). The next
    // attempt installs from the bytes on disk without downloading again.
    #[cfg(unix)]
    #[serial]
    #[test]
    fn failed_downloaded_write_completes_on_next_attempt() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), "hello world".as_bytes());

        setup_hooks_with_download(|_url, dest: &Path, _resume, on_response| {
            on_response(&crate::network::DownloadResponse {
                expected_size: Some(PATCH_BYTES.len() as u64),
                validator: None,
            })?;
            std::fs::write(dest, PATCH_BYTES)?;
            // The state directory turns read-only as the last byte lands.
            let patch_dir = dest.parent().unwrap().parent().unwrap().join("patches/1");
            std::fs::set_permissions(&patch_dir, std::fs::Permissions::from_mode(0o555))?;
            Ok(crate::network::DownloadResult {
                total_bytes: PATCH_BYTES.len() as u64,
                content_length: Some(PATCH_BYTES.len() as u64),
            })
        });
        assert!(crate::update(None).is_err());

        let patch_dir = tmp_dir.path().join("patches/1");
        fs::set_permissions(&patch_dir, fs::Permissions::from_mode(0o755))?;
        setup_hooks_with_download(crate::network::UNEXPECTED_DOWNLOAD);
        assert_eq!(crate::update(None)?, crate::UpdateStatus::UpdateInstalled);
        Ok(())
    }

    /// When a sidecar exists from a prior attempt but the partial file has
    /// been deleted (e.g. by OS cache cleanup), the updater should start a
    /// fresh download (resume_from=0) rather than sending a bogus Range header.
    #[serial]
    #[test]
    fn sidecar_exists_but_partial_file_deleted() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        // Create the lifecycle state.json without a corresponding
        // partial file (the bytes were deleted out from under us).
        let patch_dir = tmp_dir.path().join("patches/1");
        fs::create_dir_all(&patch_dir)?;
        crate::cache::disk_io::write(
            &crate::cache::lifecycle::PatchState::Downloaded {
                url: "http://example.com/patch/1".to_string(),
                hash: PATCH_HASH.to_string(),
                signature: None,
                size: 31,
            },
            &patch_dir.join("state.json"),
        )?;
        // Note: patches/1/download itself does NOT exist — file was deleted.

        setup_hooks_with_download(|_url, dest: &Path, resume, _on_response| {
            let resume_from = resume.map_or(0, |r| r.offset);
            // Should start fresh since partial file is missing.
            assert_eq!(
                resume_from, 0,
                "Expected fresh download (resume_from=0) when partial file is missing"
            );
            fs::write(dest, PATCH_BYTES)?;
            Ok(DownloadResult {
                total_bytes: PATCH_BYTES.len() as u64,
                content_length: Some(PATCH_BYTES.len() as u64),
            })
        });

        let result = crate::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        Ok(())
    }

    /// When the server ignores the Range header and returns 200 with the
    /// full file (instead of 206), the download_to_path_default code should
    /// handle this by starting fresh. Here we test the updater still
    /// succeeds end-to-end in this scenario.
    #[serial]
    #[test]
    fn server_ignores_range_header_full_download_succeeds() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        // Pre-create a partial download (in cache-rooted downloads/)
        // and Downloading state.json (in state-rooted patches/).
        let patch_dir = tmp_dir.path().join("patches/1");
        fs::create_dir_all(&patch_dir)?;
        let downloads_dir = tmp_dir.path().join("downloads");
        fs::create_dir_all(&downloads_dir)?;
        fs::write(downloads_dir.join("1"), &PATCH_BYTES[..10])?;
        crate::cache::disk_io::write(
            &crate::cache::lifecycle::PatchState::Downloading {
                url: "http://example.com/patch/1".to_string(),
                hash: PATCH_HASH.to_string(),
                signature: None,
                expected_size: None,
                validator: None,
            },
            &patch_dir.join("state.json"),
        )?;

        setup_hooks_with_download(|_url, dest: &Path, _resume, _on_response| {
            // Simulate server ignoring Range: write the full file
            // (as download_to_path_default would on a 200 response).
            fs::write(dest, PATCH_BYTES)?;
            Ok(DownloadResult {
                total_bytes: PATCH_BYTES.len() as u64,
                content_length: Some(PATCH_BYTES.len() as u64),
            })
        });

        let result = crate::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        Ok(())
    }

    /// When a download fails mid-transfer, the sidecar should remain so
    /// the next attempt can resume. Verify the sidecar survives the error.
    #[serial]
    #[test]
    fn failed_download_preserves_sidecar_for_retry() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        setup_hooks_with_download(|_url, dest: &Path, _resume, _on_response| {
            // Write partial data then fail.
            fs::write(dest, &PATCH_BYTES[..10])?;
            anyhow::bail!("Connection reset by peer");
        });

        let result = crate::update(None);
        assert!(result.is_err());

        // The lifecycle state.json was written before the download
        // started; both it (state-rooted) and the partial file
        // (cache-rooted) survive the network error so the next attempt
        // can resume.
        let patch_dir = tmp_dir.path().join("patches/1");
        assert!(
            patch_dir.join("state.json").exists(),
            "state.json should survive a download failure for retry"
        );
        assert!(
            tmp_dir.path().join("downloads/1").exists(),
            "Partial download should survive for resume"
        );

        Ok(())
    }

    /// After a failed download, a subsequent update attempt should be able
    /// to resume from the partial file left behind.
    #[serial]
    #[test]
    fn retry_after_failure_resumes_from_partial() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        // Use a const so closures don't capture a local variable.
        const SPLIT_AT: usize = 10;

        // First attempt: write partial data then fail.
        setup_hooks_with_download(|_url, dest: &Path, _resume, _on_response| {
            fs::write(dest, &PATCH_BYTES[..SPLIT_AT])?;
            anyhow::bail!("Connection timeout");
        });
        let _ = crate::update(None); // Expected to fail.

        // Second attempt: should resume from SPLIT_AT.
        setup_hooks_with_download(|_url, dest: &Path, resume, _on_response| {
            let resume_from = resume.map_or(0, |r| r.offset);
            assert_eq!(
                resume_from, SPLIT_AT as u64,
                "Expected to resume from byte {SPLIT_AT}"
            );
            // Append remaining bytes.
            use std::io::{Seek, Write};
            let mut file = fs::OpenOptions::new().write(true).open(dest)?;
            file.seek(std::io::SeekFrom::Start(resume_from))?;
            file.write_all(&PATCH_BYTES[SPLIT_AT..])?;
            Ok(DownloadResult {
                total_bytes: PATCH_BYTES.len() as u64,
                content_length: Some(PATCH_BYTES.len() as u64),
            })
        });

        let result = crate::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        Ok(())
    }

    /// When the downloaded bytes are unusable (e.g. non-zstd garbage that
    /// fails inflate), the next attempt must not try to resume from them —
    /// otherwise we'd hit the same failure on every cycle. Verify the
    /// download artifacts are cleaned up after a post-download failure.
    #[serial]
    #[test]
    fn inflate_failure_cleans_up_download_artifacts() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        setup_hooks_with_download(|_url, dest: &Path, _resume, _on_response| {
            // Write garbage that will fail zstd magic check during inflate.
            fs::write(dest, b"this is not zstd data and never will be xx")?;
            Ok(DownloadResult {
                total_bytes: 42,
                content_length: Some(42),
            })
        });

        let result = crate::update(None);
        assert!(result.is_err());

        // Inflate failure marks the patch Bad{InvalidPatchBytes}: the
        // tombstone state.json survives, but artifact files are gone so
        // the next attempt either short-circuits (Skip(KnownBad)) or
        // can re-download from a clean slate.
        let patch_dir = tmp_dir.path().join("patches/1");
        assert!(patch_dir.join("state.json").exists(), "tombstone preserved");
        assert!(
            !tmp_dir.path().join("downloads/1").exists(),
            "download artifact removed on inflate failure"
        );
        let state: crate::cache::lifecycle::PatchState =
            crate::cache::disk_io::read(&patch_dir.join("state.json")).unwrap();
        assert!(matches!(
            state,
            crate::cache::lifecycle::PatchState::Bad {
                reason: crate::cache::lifecycle::BadReason::InvalidPatchBytes,
                ..
            }
        ));

        Ok(())
    }

    /// Sets up patch 1 as `Downloaded` with its compressed bytes on disk,
    /// and returns (config, download path, installed path).
    fn downloaded_patch_1(
        tmp_dir: &TempDir,
    ) -> Result<(
        crate::config::UpdateConfig,
        std::path::PathBuf,
        std::path::PathBuf,
    )> {
        init_for_testing(tmp_dir, None);
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), "hello world".as_bytes());
        let config = crate::config::with_config(|c| Ok(c.clone()))?;
        let download = tmp_dir.path().join("downloads/1");
        fs::create_dir_all(download.parent().unwrap())?;
        fs::write(&download, PATCH_BYTES)?;
        let patch_dir = tmp_dir.path().join("patches/1");
        fs::create_dir_all(&patch_dir)?;
        crate::cache::disk_io::write(
            &crate::cache::lifecycle::PatchState::Downloaded {
                url: "http://example.com/patch/1".to_string(),
                hash: PATCH_HASH.to_string(),
                signature: None,
                size: PATCH_BYTES.len() as u64,
            },
            &patch_dir.join("state.json"),
        )?;
        Ok((config, download, patch_dir.join("dlc.vmcode")))
    }

    fn patch_1_state(tmp_dir: &TempDir) -> crate::cache::lifecycle::PatchState {
        crate::cache::disk_io::read(&tmp_dir.path().join("patches/1/state.json")).unwrap()
    }

    /// Two processes installing the same patch at once (the updater lock is
    /// per process). Another process writing `dlc.vmcode` while this one
    /// inflates and hash-checks it must not make this one see a hash
    /// mismatch and tombstone a good patch, deleting the other's install.
    #[serial]
    #[test]
    fn install_is_not_corrupted_by_another_process_writing_the_artifact() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        let (config, download, installed) = downloaded_patch_1(&tmp_dir)?;
        // Right after this process inflates, the other process's inflate
        // creates and writes `dlc.vmcode`.
        super::tests_install_race::set_between_inflate_and_check(Some(Box::new(move || {
            fs::write(&installed, b"partial output of another inflate").unwrap();
        })));
        let result = super::install_downloaded_patch(&config, 1, PATCH_HASH, &download, None);
        super::tests_install_race::set_between_inflate_and_check(None);
        assert_eq!(result?, crate::UpdateStatus::UpdateInstalled);
        assert!(matches!(
            patch_1_state(&tmp_dir),
            crate::cache::lifecycle::PatchState::Installed { .. }
        ));
        assert_eq!(
            crate::cache::hash_file(tmp_dir.path().join("patches/1/dlc.vmcode"))?,
            PATCH_HASH
        );
        Ok(())
    }

    /// Another process runs its whole install between this one's inflate
    /// and hash check. Neither removes the other's staging nor tombstones
    /// the patch.
    #[serial]
    #[test]
    fn install_finished_by_another_process_mid_install_stands() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        let (config, download, installed) = downloaded_patch_1(&tmp_dir)?;
        let other = {
            let (config, download) = (config.clone(), download.clone());
            move || {
                super::install_downloaded_patch(&config, 1, PATCH_HASH, &download, None).unwrap();
            }
        };
        setup_hooks_with_download(crate::network::UNEXPECTED_DOWNLOAD);
        let patch = crate::Patch::code(1, "http://example.com/patch/1", PATCH_HASH);
        super::tests_install_race::set_between_inflate_and_check(Some(Box::new(other)));
        let result = super::download_and_install_patch(
            &config,
            &patch,
            crate::cache::lifecycle::DownloadAction::Complete,
        );
        super::tests_install_race::set_between_inflate_and_check(None);
        assert_eq!(result?, crate::UpdateStatus::UpdateInstalled);
        assert!(matches!(
            patch_1_state(&tmp_dir),
            crate::cache::lifecycle::PatchState::Installed { .. }
        ));
        assert_eq!(crate::cache::hash_file(&installed)?, PATCH_HASH);
        Ok(())
    }

    /// A staging file of a live process is left alone; one whose process
    /// has exited is removed.
    #[cfg(unix)]
    #[test]
    fn only_dead_processes_staging_is_removed() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        let target = tmp_dir.path().join("dlc.vmcode");
        let mine = super::staging_sibling(&target, "tmp");
        fs::write(&mine, b"x")?;
        let mut child = std::process::Command::new("true").spawn()?;
        let dead_pid = child.id();
        child.wait()?;
        let dead = target.with_file_name(format!("dlc.vmcode.{dead_pid}-0.tmp"));
        fs::write(&dead, b"x")?;
        super::remove_staging_siblings(&target, "tmp");
        assert!(mine.exists());
        assert!(!dead.exists());
        Ok(())
    }

    /// Two processes installing the same patch: the first finishes and
    /// deletes the compressed download, then the second gets to inflate. The
    /// second fails, but must not tombstone the patch the first installed.
    #[serial]
    #[test]
    fn install_after_another_process_installed_keeps_its_install() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        let (config, download, installed) = downloaded_patch_1(&tmp_dir)?;
        // The first process installs.
        assert_eq!(
            super::install_downloaded_patch(&config, 1, PATCH_HASH, &download, None)?,
            crate::UpdateStatus::UpdateInstalled
        );
        assert!(!download.exists(), "install removes the download");
        // The second, which decided `Complete` before that, now installs.
        assert!(super::install_downloaded_patch(&config, 1, PATCH_HASH, &download, None).is_err());
        assert!(matches!(
            patch_1_state(&tmp_dir),
            crate::cache::lifecycle::PatchState::Installed { .. }
        ));
        assert!(installed.exists(), "the first process's install stays");
        Ok(())
    }

    /// An inflate that fails on an I/O error (here a download it can't
    /// read; a full disk fails the same way) is no evidence the patch is
    /// bad: it isn't tombstoned, and a later attempt installs it.
    #[cfg(unix)]
    #[serial]
    #[test]
    fn inflate_io_failure_does_not_tombstone() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp_dir = TempDir::new().unwrap();
        // Root reads the file whatever its mode.
        if unsafe { libc::geteuid() } == 0 {
            return Ok(());
        }
        let (config, download, _installed) = downloaded_patch_1(&tmp_dir)?;
        fs::set_permissions(&download, fs::Permissions::from_mode(0o000))?;
        let result = super::install_downloaded_patch(&config, 1, PATCH_HASH, &download, None);
        fs::set_permissions(&download, fs::Permissions::from_mode(0o644))?;
        assert!(result.is_err());
        assert!(matches!(
            patch_1_state(&tmp_dir),
            crate::cache::lifecycle::PatchState::Downloaded { .. }
        ));
        assert_eq!(
            super::install_downloaded_patch(&config, 1, PATCH_HASH, &download, None)?,
            crate::UpdateStatus::UpdateInstalled
        );
        Ok(())
    }

    /// A process that decided to fetch a patch another process has since
    /// installed stops with success before touching its files or state.
    #[serial]
    #[test]
    fn already_installed_patch_is_left_alone() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        let (config, download, installed) = downloaded_patch_1(&tmp_dir)?;
        assert_eq!(
            super::install_downloaded_patch(&config, 1, PATCH_HASH, &download, None)?,
            crate::UpdateStatus::UpdateInstalled
        );
        let before = fs::read(&installed)?;
        setup_hooks_with_download(crate::network::UNEXPECTED_DOWNLOAD);
        let patch = crate::Patch::code(1, "http://example.com/patch/1", PATCH_HASH);
        assert_eq!(
            super::download_and_install_patch(
                &config,
                &patch,
                crate::cache::lifecycle::DownloadAction::Fresh
            )?,
            crate::UpdateStatus::UpdateInstalled
        );
        assert!(matches!(
            patch_1_state(&tmp_dir),
            crate::cache::lifecycle::PatchState::Installed { .. }
        ));
        assert_eq!(fs::read(&installed)?, before);
        Ok(())
    }

    /// Two processes installing the same patch's assets: the other
    /// finishes its install between this one staging its assets and moving
    /// them into place. Both succeed, and no staging is left behind.
    #[serial]
    #[test]
    fn concurrent_asset_installs_both_succeed() -> Result<()> {
        use crate::network::{testing_set_network_hooks, DownloadResult};
        const BLOB: &[u8] = b"hello, world!";
        const BH: &str = "68e656b251e67e8358bef8483ab0d51c6619f3e7a1a9f0e75838d41ff368f728";
        const M1: &str = r#"{"version":1,"assets":{"a/b.txt":{"hash":"68e656b251e67e8358bef8483ab0d51c6619f3e7a1a9f0e75838d41ff368f728","size":13}}}"#;
        const M1H: &str = "e3a3c8971a5278a71f0050fc3ad6e2b10fae36145996ec89ec6450cbd4bec491";
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        testing_set_network_hooks(
            |_, _| unreachable!(),
            |url, dest, _, _| {
                let b: &[u8] = if url == "http://c/1/m" {
                    M1.as_bytes()
                } else if url == format!("http://c/1/b/{BH}") {
                    BLOB
                } else {
                    anyhow::bail!("unexpected {url}")
                };
                fs::write(dest, b)?;
                Ok(DownloadResult {
                    total_bytes: b.len() as u64,
                    content_length: Some(b.len() as u64),
                })
            },
            |_, _| Ok(()),
        );
        let config = crate::config::with_config(|c| Ok(c.clone()))?;
        let manifest = crate::network::PatchAssetManifestRef {
            manifest_url: "http://c/1/m".into(),
            blob_base_url: "http://c/1/b".into(),
            hash: M1H.into(),
            hash_signature: None,
        };
        let other = {
            let (config, manifest) = (config.clone(), manifest.clone());
            move || super::install_patch_assets(&config, 1, &manifest, true).unwrap()
        };
        super::tests_install_race::set_before_assets_swap(Some(Box::new(other)));
        let result = super::install_patch_assets(&config, 1, &manifest, true);
        super::tests_install_race::set_before_assets_swap(None);
        result?;
        let assets = tmp_dir.path().join("patches/1/assets");
        assert_eq!(fs::read(assets.join("files/a/b.txt"))?, BLOB);
        let left: Vec<_> = fs::read_dir(tmp_dir.path().join("patches/1"))?
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "assets")
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
        Ok(())
    }

    /// Covers two scenarios that look identical on disk but used to manifest
    /// as the customer-reported 416 loop:
    ///
    /// 1. The app was killed between the download finishing and install
    ///    starting. The bytes are valid; we just need to install them.
    /// 2. A post-download step (inflate / hash / install) failed previously.
    ///
    /// Both leave the sidecar with `expected_size == file_size`. Resuming
    /// from that offset would send `Range: bytes=N-` for an N-byte file and
    /// get HTTP 416. Verify we skip the network request entirely and let the
    /// install path validate the existing bytes.
    #[serial]
    #[test]
    fn full_size_partial_skips_download_and_installs() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);

        let base = "hello world";
        let apk_path = tmp_dir.path().join("base.apk");
        write_fake_apk(apk_path.to_str().unwrap(), base.as_bytes());

        // Simulate the post-download / pre-install state: full-size
        // download file (cache-rooted) plus a `Downloaded` state.json
        // (state-rooted).
        let patch_dir = tmp_dir.path().join("patches/1");
        fs::create_dir_all(&patch_dir)?;
        let downloads_dir = tmp_dir.path().join("downloads");
        fs::create_dir_all(&downloads_dir)?;
        fs::write(downloads_dir.join("1"), PATCH_BYTES)?;
        crate::cache::disk_io::write(
            &crate::cache::lifecycle::PatchState::Downloaded {
                url: "http://example.com/patch/1".to_string(),
                hash: PATCH_HASH.to_string(),
                signature: None,
                size: PATCH_BYTES.len() as u64,
            },
            &patch_dir.join("state.json"),
        )?;

        // The download hook must NOT be called — bytes are already on disk.
        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: true,
                    patch: Some(crate::Patch::code(
                        1,
                        "http://example.com/patch/1",
                        PATCH_HASH,
                    )),
                    rolled_back_patch_numbers: None,
                })
            },
            crate::network::UNEXPECTED_DOWNLOAD,
            |_url, _event| Ok(()),
        );

        let result = crate::update(None)?;
        assert_eq!(result, crate::UpdateStatus::UpdateInstalled);

        Ok(())
    }
}

#[cfg(test)]
mod multi_engine_tests {
    use anyhow::Result;
    use serial_test::serial;
    use tempfile::TempDir;

    use crate::{
        network::{testing_set_network_hooks, PatchCheckResponse, UNEXPECTED_DOWNLOAD},
        report_launch_start, report_launch_success,
        test_utils::install_fake_patch,
        updater::tests::init_for_testing,
        with_mut_state, with_state,
    };

    /// Sets up no-op network hooks so that the fire-and-forget thread spawned
    /// by `report_launch_success` completes instantly without network I/O.
    /// This prevents leaked threads from interfering with subsequent serial
    /// tests that use mock servers.
    fn set_noop_network_hooks() {
        testing_set_network_hooks(
            |_url, _request| {
                Ok(PatchCheckResponse {
                    patch_available: false,
                    patch: None,
                    rolled_back_patch_numbers: None,
                })
            },
            UNEXPECTED_DOWNLOAD,
            |_url, _event| Ok(()),
        );
    }

    /// This test demonstrates what would happen if report_launch_start() is called multiple times.
    ///
    /// IMPORTANT: In production, this scenario does NOT occur because:
    /// - The C++ TryLoadFromPatch() in runtime/shorebird/patch_cache.cc uses std::once_flag
    /// - This ensures shorebird_report_launch_start() is only called once per process
    /// - The call happens right before the patched snapshot is actually loaded
    ///
    /// This test documents the Rust API behavior in isolation:
    /// If report_launch_start() IS called multiple times (e.g., from tests or custom embedders):
    ///
    /// Scenario:
    /// 1. Engine A: starts boot (sets currently_booting_patch)
    /// 2. Engine A: completes boot (clears currently_booting_patch)
    /// 3. Engine B: starts boot (RE-SETS currently_booting_patch)
    /// 4. Process is killed before Engine B completes
    /// 5. On restart, crash recovery sees currently_booting_patch set and marks patch as bad
    ///
    /// This would be a FALSE POSITIVE - the patch didn't actually fail.
    #[serial]
    #[test]
    fn multi_engine_false_positive_rollback() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        set_noop_network_hooks();

        // Install a patch
        install_fake_patch(1)?;

        // Verify patch is installed and ready to boot
        with_mut_state(|state| {
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            assert!(state.currently_booting_patch().is_none());
            assert!(!state.is_known_bad_patch(1));
            Ok(())
        })?;

        // ========================================
        // Engine A: Full successful boot cycle
        // ========================================
        report_launch_start()?;

        with_state(|state| {
            // currently_booting_patch should be set
            assert_eq!(state.currently_booting_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        report_launch_success()?;

        with_state(|state| {
            // After success, currently_booting_patch should be cleared
            assert!(state.currently_booting_patch().is_none());
            // And last_successfully_booted_patch should be set
            assert_eq!(
                state.last_successfully_booted_patch().map(|p| p.number),
                Some(1)
            );
            Ok(())
        })?;

        // ========================================
        // Engine B: Starts boot but process is killed
        // ========================================
        // In real scenario, this is another FlutterEngine in the same process
        // calling report_launch_start() after Engine A already finished.
        report_launch_start()?;

        with_state(|state| {
            // BUG: currently_booting_patch is now set AGAIN!
            // This is the root cause - Engine B re-set the flag.
            assert_eq!(state.currently_booting_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        // Process is killed here (Engine B never calls report_launch_success)
        // We simulate this by reinitializing without completing Engine B's boot.

        // ========================================
        // New process: Crash recovery kicks in
        // ========================================
        init_for_testing(&tmp_dir, None);
        set_noop_network_hooks();

        // The patch should NOT be marked as bad (Engine A booted successfully!)
        // But when report_launch_start() is called multiple times at the Rust level,
        // the second call re-sets currently_booting_patch, causing a false positive.
        //
        // NOTE: The C++ fix in TryLoadFromPatch() uses std::once_flag to prevent
        // multiple calls, so this scenario cannot happen in production. This test
        // documents the Rust API behavior when called directly without that guard.
        with_mut_state(|state| {
            // When report_launch_start() is called multiple times without a guard,
            // the patch is incorrectly marked as known bad.
            assert!(
                state.is_known_bad_patch(1),
                "Expected patch to be marked bad when report_launch_start() called twice"
            );

            // The next_boot_patch is None because patch was marked as bad
            assert!(
                state.next_boot_patch().is_none(),
                "Expected next_boot_patch to be None after patch marked bad"
            );

            Ok(())
        })?;

        Ok(())
    }

    /// Test that interleaved start/success calls are handled correctly when
    /// successes come after all starts.
    ///
    /// Scenario: start_A, start_B, success_A, [crash]
    /// This works correctly because success_A clears the flag before the crash.
    ///
    /// NOTE: In production, the C++ std::once_flag in TryLoadFromPatch() prevents
    /// multiple report_launch_start() calls. This test documents Rust API behavior.
    #[serial]
    #[test]
    fn interleaved_boot_calls_success_clears_flag() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        set_noop_network_hooks();

        install_fake_patch(1)?;

        // start_A
        report_launch_start()?;
        // start_B (simulated - same call, re-sets the same flag)
        report_launch_start()?;

        with_state(|state| {
            assert_eq!(state.currently_booting_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        // success_A
        report_launch_success()?;

        with_state(|state| {
            // Flag is cleared by success_A
            assert!(state.currently_booting_patch().is_none());
            Ok(())
        })?;

        // Process killed here - success_B never called
        init_for_testing(&tmp_dir, None);
        set_noop_network_hooks();

        with_mut_state(|state| {
            // This should work correctly because success_A already cleared the flag
            assert!(!state.is_known_bad_patch(1));
            assert_eq!(state.next_boot_patch().map(|p| p.number), Some(1));
            Ok(())
        })?;

        Ok(())
    }
}

/// Regression tests asserting the patch-check request's `current_patch_number`
/// carries the running patch, not the boot breadcrumb (`currently_booting_patch`)
/// which `report_launch_success` clears before any patch check fires. Covers
/// both construction sites: `check_for_downloadable_update` and `update`.
#[cfg(test)]
mod patch_check_current_patch_number_tests {
    use anyhow::Result;
    use serial_test::serial;
    use std::sync::atomic::{AtomicI64, Ordering};
    use tempfile::TempDir;

    use crate::{
        check_for_downloadable_update,
        network::{testing_set_network_hooks, PatchCheckResponse, UNEXPECTED_DOWNLOAD},
        report_launch_start, report_launch_success,
        test_utils::install_fake_patch,
        update,
        updater::tests::init_for_testing,
        with_state,
    };

    /// `current_patch_number` was `None` on the wire (the bug we're guarding).
    const FIELD_OMITTED: i64 = -1;
    /// The patch-check hook never ran.
    const HOOK_NOT_CALLED: i64 = i64::MIN;

    /// Last `current_patch_number` seen by the patch-check hook. Shared by
    /// both tests; safe because they are `#[serial]` (only one runs at a
    /// time) and `arrange_capturing_hooks` resets it before each check.
    static CAPTURED: AtomicI64 = AtomicI64::new(HOOK_NOT_CALLED);

    /// Installs patch 1 and completes a full boot, then asserts the steady
    /// state in which patch checks actually run: the boot breadcrumb is
    /// cleared, but the process is still running patch 1. Reading
    /// `currently_booting_patch` here yields `None` — that is precisely the
    /// regression this guards against.
    fn boot_patch_one(tmp_dir: &TempDir) -> Result<()> {
        init_for_testing(tmp_dir, None);
        install_fake_patch(1)?;
        report_launch_start()?;
        report_launch_success()?;
        with_state(|state| {
            // Steady state: the boot breadcrumb is cleared, yet patch 1 is
            // still the running patch.
            assert!(state.currently_booting_patch().is_none());
            assert_eq!(state.running_patch().map(|p| p.number), Some(1));
            Ok(())
        })
    }

    /// Installs network hooks whose patch-check leg records the request's
    /// `current_patch_number` into `CAPTURED` (`None` -> `FIELD_OMITTED`) and
    /// reports no available update.
    fn arrange_capturing_hooks() {
        CAPTURED.store(HOOK_NOT_CALLED, Ordering::SeqCst);
        testing_set_network_hooks(
            |_url, request| {
                CAPTURED.store(
                    request
                        .current_patch_number
                        .map(|n| n as i64)
                        .unwrap_or(FIELD_OMITTED),
                    Ordering::SeqCst,
                );
                Ok(PatchCheckResponse {
                    patch_available: false,
                    patch: None,
                    rolled_back_patch_numbers: None,
                })
            },
            // No update is offered, so no download; booting patch 1
            // queued its install event, which update() sends.
            UNEXPECTED_DOWNLOAD,
            |_url, _event| Ok(()),
        );
    }

    #[serial]
    #[test]
    fn check_for_downloadable_update_sends_running_patch() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        boot_patch_one(&tmp_dir)?;
        arrange_capturing_hooks();

        check_for_downloadable_update(None)?;

        // 1 = running patch sent; -1 = field omitted (the bug); i64::MIN = hook never ran.
        assert_eq!(CAPTURED.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[serial]
    #[test]
    fn update_sends_running_patch() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        boot_patch_one(&tmp_dir)?;
        arrange_capturing_hooks();

        update(None)?;

        // 1 = running patch sent; -1 = field omitted (the bug); i64::MIN = hook never ran.
        assert_eq!(CAPTURED.load(Ordering::SeqCst), 1);
        Ok(())
    }
}

#[cfg(test)]
mod failure_classification_tests {
    use super::{classify_failure, FailureCategory, UpdateError};
    use crate::network::NetworkError;
    use std::io::{Error as IoError, ErrorKind};

    #[test]
    fn io_out_of_space_and_permission_win() {
        assert_eq!(
            classify_failure(&anyhow::Error::new(IoError::from(ErrorKind::StorageFull))),
            FailureCategory::OutOfSpace
        );
        assert_eq!(
            classify_failure(&anyhow::Error::new(IoError::from(
                ErrorKind::PermissionDenied
            ))),
            FailureCategory::PermissionDenied
        );
    }

    #[test]
    fn network_errors_classify() {
        assert_eq!(
            classify_failure(&anyhow::Error::new(NetworkError::Transport)),
            FailureCategory::Network
        );
        assert_eq!(
            classify_failure(&anyhow::Error::new(NetworkError::Server {
                status: 503,
                error: None
            })),
            FailureCategory::Server
        );
    }

    #[test]
    fn unexpected_response_is_network() {
        // A captive portal's 200 page never reached our server.
        assert_eq!(
            classify_failure(&anyhow::Error::new(NetworkError::UnexpectedResponse)),
            FailureCategory::Network
        );
    }

    #[test]
    fn transport_error_with_an_os_cause_is_network() {
        let io = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let err = anyhow::Error::new(io).context(NetworkError::Transport);
        assert_eq!(classify_failure(&err), FailureCategory::Network);
    }

    #[test]
    fn update_errors_classify() {
        assert_eq!(
            classify_failure(&anyhow::Error::new(UpdateError::BadServerResponse)),
            FailureCategory::Server
        );
        assert_eq!(
            classify_failure(&anyhow::Error::new(super::UpdateError::CorruptPatch)),
            FailureCategory::CorruptPatch
        );
    }

    #[test]
    fn os_error_kind_beats_corrupt_patch_tag() {
        // A disk-full while inflating is tagged CorruptPatch but must report
        // OutOfSpace — the underlying OS kind takes priority.
        let err = anyhow::Error::new(IoError::from(ErrorKind::StorageFull))
            .context(UpdateError::CorruptPatch);
        assert_eq!(classify_failure(&err), FailureCategory::OutOfSpace);
    }

    #[test]
    fn generic_io_is_filesystem() {
        assert_eq!(
            classify_failure(&anyhow::Error::new(IoError::from(ErrorKind::NotFound))),
            FailureCategory::Filesystem
        );
    }

    #[test]
    fn untyped_error_is_unknown() {
        assert_eq!(
            classify_failure(&anyhow::anyhow!("something went wrong")),
            FailureCategory::Unknown
        );
    }

    #[test]
    fn context_wrapping_preserves_classification() {
        // Extra `.context()` layers (as added at real origins) must not defeat
        // downcast-based classification.
        let err = anyhow::Error::new(NetworkError::Server {
            status: 500,
            error: None,
        })
        .context("while checking for a patch");
        assert_eq!(classify_failure(&err), FailureCategory::Server);
    }

    #[test]
    fn codes_and_retryability_cover_all_categories() {
        use FailureCategory::*;
        // Exhaustive: every variant's stable code string and retryable flag.
        let cases = [
            (Network, "network", true),
            (Server, "server", true),
            (OutOfSpace, "out_of_space", false),
            (PermissionDenied, "permission_denied", false),
            (Filesystem, "filesystem", false),
            (CorruptPatch, "corrupt_patch", false),
            (InvalidSignature, "invalid_signature", false),
            (Unknown, "unknown", true),
        ];
        for (category, code, retryable) in cases {
            assert_eq!(category.code(), code, "code for {category:?}");
            assert_eq!(
                category.retryable(),
                retryable,
                "retryable for {category:?}"
            );
        }
    }

    #[test]
    fn corrupt_patch_error_displays() {
        assert_eq!(
            UpdateError::CorruptPatch.to_string(),
            "Downloaded patch was invalid"
        );
    }

    #[test]
    fn init_requires_a_verifier_when_a_public_key_is_configured() {
        use super::{require_signature_verifier, InitError};
        use crate::yaml::YamlConfig;
        let signed = YamlConfig::from_yaml("app_id: 1234\npatch_public_key: abc\n").unwrap();
        let unsigned = YamlConfig::from_yaml("app_id: 1234\n").unwrap();
        assert!(matches!(
            require_signature_verifier(&signed, false),
            Err(InitError::NoSignatureVerifier)
        ));
        assert!(require_signature_verifier(&signed, true).is_ok());
        assert!(require_signature_verifier(&unsigned, false).is_ok());
    }
}

#[cfg(test)]
mod unreadable_state_tests {
    use super::tests::init_for_testing;
    use super::*;
    use crate::test_utils::install_fake_patch;
    use serial_test::serial;
    use tempfile::TempDir;

    /// Makes state.json unreadable the way a protected file is before first
    /// unlock: it exists, but reading it fails. Returns its saved contents.
    fn make_state_unreadable(tmp_dir: &TempDir) -> Vec<u8> {
        let path = tmp_dir.path().join("state.json");
        let saved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        saved
    }

    fn make_state_readable(tmp_dir: &TempDir, saved: Vec<u8>) {
        let path = tmp_dir.path().join("state.json");
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, saved).unwrap();
    }

    fn held_unreadable_state() -> Option<UnreadableState> {
        UNREADABLE_STATE.lock().unwrap().clone()
    }

    #[serial]
    #[test]
    fn unreadable_state_at_boot_is_reported_once_it_reads() -> anyhow::Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        crate::network::testing_set_network_hooks(
            |_, _| panic!("unexpected patch check"),
            crate::network::UNEXPECTED_DOWNLOAD,
            // Offline, so the report stays queued for the test to read.
            |_, _| anyhow::bail!("offline"),
        );
        install_fake_patch(1)?;
        let saved = make_state_unreadable(&tmp_dir);

        // The engine's launch sequence, before first unlock.
        assert!(crate::next_boot_patch().is_err());
        assert!(crate::report_launch_start().is_err());
        assert!(held_unreadable_state().unwrap().booted_base);
        // Still locked: the report stays held.
        protected_data_available();
        assert!(held_unreadable_state().is_some());

        make_state_readable(&tmp_dir, saved);
        protected_data_available();
        assert_eq!(held_unreadable_state(), None);

        with_state(|state| {
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1);
            let event = &events[0];
            assert_eq!(event.identifier, EventType::UpdaterDiagnostic);
            assert_eq!(event.kind.as_deref(), Some("state_unreadable"));
            assert_eq!(event.failure_category, None);
            assert_eq!(event.patch_number, 1);
            let message = event.message.as_deref().unwrap();
            assert!(
                message.starts_with("state_unreadable: booted_base=true,patch_installed=true,"),
                "{message}"
            );
            assert!(message.contains("state.json"), "{message}");
            // A directory opens, so its read error comes from inside the
            // JSON reader; the EPERM test below covers the category.
            assert!(message.contains(",category="), "{message}");
            Ok(())
        })?;
        // Reported once.
        with_state(|state| {
            assert_eq!(state.copy_events(10).len(), 1);
            Ok(())
        })?;
        Ok(())
    }

    #[serial]
    #[test]
    fn protected_data_available_harvests_pending_crash_and_arms_capture() -> anyhow::Result<()> {
        use crate::updater::tests::FakeExternalFileProvider;
        let tmp_dir = TempDir::new().unwrap();
        testing_reset_config();
        crate::crash_reporting::reset_for_test();

        // Seed a valid state.json, then make it unreadable to simulate an iOS
        // launch before first unlock.
        init_for_testing(&tmp_dir, None);
        let saved = make_state_unreadable(&tmp_dir);

        // Leave a pending_crash.bin from a prior launch.
        let mut image_kinds = [0u8; crate::crash_reporting::MAX_CRASH_FRAMES];
        let mut pc_offsets = [0u64; crate::crash_reporting::MAX_CRASH_FRAMES];
        image_kinds[0] = crate::crash_reporting::CrashImageKind::Host as u8;
        pc_offsets[0] = 0x2040;
        let prior_crash = crate::crash_reporting::CrashRecordV1 {
            patch_number: 0,
            exception_class_id: 0,
            signal: 11,
            frame_count: 1,
            image_kinds,
            pc_offsets,
            timestamp: 1_700_000_001,
        };
        std::fs::write(
            crate::crash_reporting::pending_crash_path(tmp_dir.path()),
            prior_crash.to_bytes(),
        )?;

        testing_reset_config();
        crate::crash_reporting::reset_for_test();
        let cache_dir = tmp_dir.path().to_str().unwrap().to_string();
        let libapp_path = tmp_dir
            .path()
            .join("lib/arch/libapp.so")
            .to_str()
            .unwrap()
            .to_string();
        let init_result = crate::init(
            crate::AppConfig {
                app_storage_dir: cache_dir.clone(),
                code_cache_dir: cache_dir,
                release_version: "1.0.0+1".to_string(),
                host_bundle_id: None,
                original_libapp_paths: vec![libapp_path],
            },
            Box::new(FakeExternalFileProvider {}),
            "app_id: 1234\ncrash_reporting: true\n",
        );
        assert_eq!(init_result, Err(InitError::FailedToCleanUpFailedPatch));
        assert!(!crate::crash_reporting::is_armed());

        // Offline so the background flush leaves the harvested report persisted.
        crate::network::testing_set_network_hooks(
            |_, _| panic!("unexpected patch check"),
            crate::network::UNEXPECTED_DOWNLOAD,
            |_, _| anyhow::bail!("offline"),
        );

        // Still locked: stays disarmed and leaves pending_crash.bin untouched.
        protected_data_available();
        assert!(!crate::crash_reporting::is_armed());
        assert!(crate::crash_reporting::pending_crash_path(tmp_dir.path()).exists());

        // Unlocked: harvests pending_crash.bin into state and arms capture.
        make_state_readable(&tmp_dir, saved);
        protected_data_available();
        testing_wait_for_event_flushes();
        assert!(crate::crash_reporting::is_armed());

        let pending = with_state(|state| Ok(state.pending_crash_report().cloned()))?
            .expect("pending crash should be harvested into state");
        assert_eq!(
            pending.frames,
            vec![crate::crash_reporting::CrashFramePayload {
                image_kind: crate::crash_reporting::CrashImageKind::Host,
                pc_offset: 0x2040,
            }]
        );

        // Calling protected_data_available() again once armed is a no-op and
        // does not disturb a new crash written during this launch.
        crate::crash_reporting::report_crash_from_c_api(
            99,
            0,
            1,
            &[crate::crash_reporting::CrashImageKind::Release as u8],
            &[0x4080],
        );
        protected_data_available();
        let current = crate::crash_reporting::take_pending_crash(tmp_dir.path())
            .expect("in-process crash record should remain intact");
        assert_eq!(current.exception_class_id, 99);

        crate::crash_reporting::reset_for_test();
        Ok(())
    }

    #[serial]
    #[test]
    fn unreadable_state_without_a_patch_reports_patch_zero() -> anyhow::Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        let saved = make_state_unreadable(&tmp_dir);

        // A Dart-side call, not the engine asking what to boot.
        assert!(crate::running_patch().is_err());
        assert!(!held_unreadable_state().unwrap().booted_base);

        make_state_readable(&tmp_dir, saved);
        with_state(|state| {
            let events = state.copy_events(10);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].patch_number, 0);
            assert!(events[0]
                .message
                .as_deref()
                .unwrap()
                .starts_with("state_unreadable: booted_base=false,patch_installed=false,"));
            Ok(())
        })?;
        Ok(())
    }

    #[cfg(unix)]
    #[serial]
    #[test]
    fn unreadable_state_file_permission_is_reported_as_permission_denied() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        install_fake_patch(1)?;
        let path = tmp_dir.path().join("state.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))?;
        if std::fs::read(&path).is_ok() {
            // Running as root: permissions don't stop the read.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            return Ok(());
        }
        assert!(crate::next_boot_patch().is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        protected_data_available();
        let events = with_state(|state| Ok(state.copy_events(10)))?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].patch_number, 1);
        let message = events[0].message.as_deref().unwrap();
        assert!(
            message.contains(",category=permission_denied ("),
            "{message}"
        );
        Ok(())
    }

    #[serial]
    #[test]
    fn unreadable_permission_denied_is_categorized() -> anyhow::Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing(&tmp_dir, None);
        with_config(|config| {
            // What iOS returns (EPERM) for a protected file before first
            // unlock. By kind, since raw error 1 means something else on
            // Windows.
            let err =
                anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                    .context("Failed to read file 'state.json'");
            let unreadable = UnreadableState {
                first_failed_at: 7,
                booted_base: true,
                message: event_error_message(&err, config),
                category: classify_failure(&err),
            };
            let (_lock, mut state) = load_state(config)?;
            let event = unreadable_state_event(&mut state, config, &unreadable);
            assert_eq!(event.identifier, EventType::UpdaterDiagnostic);
            assert_eq!(event.kind.as_deref(), Some("state_unreadable"));
            let message = event.message.unwrap();
            assert!(
                message.starts_with(
                    "state_unreadable: booted_base=true,patch_installed=false,first_failed_at=7,category=permission_denied ("
                ),
                "{message}"
            );
            assert!(message.contains("state.json"), "{message}");
            Ok(())
        })
    }
}

#[cfg(test)]
mod host_field_tests {
    use super::tests::init_for_testing_with_yaml;
    use crate::config::with_config;
    use crate::events::{EventType, PatchEvent};
    use crate::network::PatchCheckRequest;
    use serial_test::serial;
    use tempfile::TempDir;

    #[serial]
    #[test]
    fn module_events_and_checks_carry_host_fields() {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing_with_yaml(&tmp_dir, None, "\nrelease_version: \"module-7\"");
        let mut config = with_config(|config| Ok(config.clone())).unwrap();
        config.host_bundle_id = Some("com.example.host".to_string());

        let event = PatchEvent::new(&config, EventType::PatchInstallSuccess, 1, "c".into(), None);
        assert_eq!(event.release_version, "module-7");
        assert_eq!(event.host_bundle_id.as_deref(), Some("com.example.host"));
        assert_eq!(event.host_version.as_deref(), Some("1.0.0+1"));

        let request = PatchCheckRequest::new(&config, "c", None);
        assert_eq!(request.release_version, "module-7");
        assert_eq!(request.host_bundle_id.as_deref(), Some("com.example.host"));
        assert_eq!(request.host_version.as_deref(), Some("1.0.0+1"));
    }

    #[serial]
    #[test]
    fn full_app_sends_bundle_id_but_no_host_version() {
        let tmp_dir = TempDir::new().unwrap();
        init_for_testing_with_yaml(&tmp_dir, None, "");
        let mut config = with_config(|config| Ok(config.clone())).unwrap();
        config.host_bundle_id = Some("com.example.app".to_string());

        let event = PatchEvent::new(&config, EventType::PatchInstallSuccess, 1, "c".into(), None);
        assert_eq!(event.release_version, "1.0.0+1");
        assert_eq!(event.host_bundle_id.as_deref(), Some("com.example.app"));
        assert_eq!(event.host_version, None);

        let request = PatchCheckRequest::new(&config, "c", None);
        assert_eq!(request.host_bundle_id.as_deref(), Some("com.example.app"));
        assert_eq!(request.host_version, None);
    }

    #[serial]
    #[test]
    fn asset_patch_c_api_and_deferred_live_rollback_cleanup() {
        use crate::c_api::engine::{
            shorebird_free_string, shorebird_next_boot_patch_assets_dir,
            shorebird_next_boot_patch_path,
        };
        use crate::cache::{asset_manifest, lifecycle::PatchState};
        use crate::updater::tests::init_for_testing;

        let tmp = TempDir::new().unwrap();
        init_for_testing(&tmp, None);
        assert!(shorebird_next_boot_patch_assets_dir().is_null());

        crate::with_mut_state(|state| {
            let lc = state.lifecycle_mut();
            let installed = PatchState::Installed {
                signature: None,
                size: 0,
                has_code_artifact: false,
            };
            lc.write_state(1, &installed)?;
            let dir = lc.installed_assets_dir(1);
            std::fs::create_dir_all(asset_manifest::asset_files_path(&dir))?;
            std::fs::write(
                asset_manifest::manifest_path(&dir),
                r#"{"version":1,"assets":{}}"#,
            )?;
            lc.promote_to_next_boot(1, None)
        })
        .unwrap();

        assert!(shorebird_next_boot_patch_path().is_null());
        let ptr = shorebird_next_boot_patch_assets_dir();
        assert!(!ptr.is_null());
        let dir = unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_str()
            .unwrap()
            .to_string();
        unsafe { shorebird_free_string(ptr) };
        assert!(dir.ends_with("patches/1/assets") || dir.ends_with(r"patches\1\assets"));

        crate::report_launch_start().unwrap();
        super::roll_back_patches_if_needed(vec![1]).unwrap();
        assert!(shorebird_next_boot_patch_assets_dir().is_null());
        assert!(std::path::Path::new(&dir).is_dir());

        init_for_testing(&tmp, None);
        assert!(!tmp.path().join("patches/1").exists());
    }

    #[serial]
    #[test]
    fn asset_install_verifies_reuses_and_rejects_bad_offers() {
        use crate::network::{testing_set_network_hooks, DownloadResult};
        use crate::{UpdateError, UpdateStatus};
        use std::sync::Mutex;

        const BLOB: &[u8] = b"hello, world!";
        const BH: &str = "68e656b251e67e8358bef8483ab0d51c6619f3e7a1a9f0e75838d41ff368f728";
        const M1: &str = r#"{"version":1,"assets":{"a/b.txt":{"hash":"68e656b251e67e8358bef8483ab0d51c6619f3e7a1a9f0e75838d41ff368f728","size":13}}}"#;
        const M1H: &str = "e3a3c8971a5278a71f0050fc3ad6e2b10fae36145996ec89ec6450cbd4bec491";
        const M3: &str = r#"{"version":1,"assets":{"a/x.txt":{"hash":"0000000000000000000000000000000000000000000000000000000000000000","size":4}}}"#;
        const M3H: &str = "f0cafa2a856c07bb2d40076f3490bac2a2bc09a1ff1213ad48e98d95204c943e";
        static RESP: Mutex<String> = Mutex::new(String::new());
        static GETS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let hooks = || {
            testing_set_network_hooks(
                |_, _| Ok(serde_json::from_str(&RESP.lock().unwrap())?),
                |url, dest, _, _| {
                    GETS.lock().unwrap().push(url.into());
                    let b: &[u8] = match url {
                        "http://c/1/m" | "http://c/2/m" => M1.as_bytes(),
                        "http://c/3/m" => M3.as_bytes(),
                        u if u == format!("http://c/1/b/{BH}") => BLOB,
                        u if u.starts_with("http://c/3/b/") => b"nope",
                        _ => anyhow::bail!("unexpected {url}"),
                    };
                    std::fs::write(dest, b)?;
                    let n = b.len() as u64;
                    Ok(DownloadResult {
                        total_bytes: n,
                        content_length: Some(n),
                    })
                },
                |_, _| Ok(()),
            );
        };
        let set_offer = |n: usize, code: &str, h: &str, sig: &str| {
            let s = format!(
                r#"{{"patch_available":true,"patch":{{"number":{n},{code}"asset_manifest":{{"manifest_url":"http://c/{n}/m","blob_base_url":"http://c/{n}/b","hash":"{h}"{sig}}}}}}}"#
            );
            *RESP.lock().unwrap() = s;
            GETS.lock().unwrap().clear();
        };

        let err = || {
            super::update(None)
                .unwrap_err()
                .downcast::<UpdateError>()
                .unwrap()
        };
        let asset = || {
            std::fs::read(
                super::next_boot_patch_assets_dir()
                    .unwrap()
                    .unwrap()
                    .join("files/a/b.txt"),
            )
            .unwrap()
        };

        let tmp = TempDir::new().unwrap();
        crate::updater::tests::init_for_testing(&tmp, None);
        hooks();
        set_offer(1, "", M1H, "");
        assert!(super::check_for_downloadable_update(None).unwrap());
        assert_eq!(super::update(None).unwrap(), UpdateStatus::UpdateInstalled);
        assert_eq!(GETS.lock().unwrap().len(), 2);
        assert_eq!(super::next_boot_patch_path().unwrap(), None);
        assert_eq!(asset(), BLOB);
        super::validate_next_boot_patch().unwrap();
        super::report_launch_start().unwrap();
        super::report_launch_success().unwrap();

        set_offer(2, "", M1H, "");
        assert_eq!(super::update(None).unwrap(), UpdateStatus::UpdateInstalled);
        assert_eq!(*GETS.lock().unwrap(), vec!["http://c/2/m"]);
        assert_eq!(asset(), BLOB);

        // Offered under another manifest hash, patch 1's installed manifest
        // doesn't match; it is the running patch, so it is left in place
        // and nothing is fetched.
        set_offer(1, "", M3H, "");
        assert!(super::update(None).is_err());
        assert!(GETS.lock().unwrap().is_empty());
        assert!(super::next_boot_patch_assets_dir()
            .unwrap()
            .unwrap()
            .ends_with(std::path::Path::new("patches/2/assets")));

        // Patch 1, the booted fallback, offered again over the never-booted 2
        // is made next boot from disk: its manifest hashes to the offer, so
        // nothing is fetched.
        set_offer(1, "", M1H, "");
        assert!(super::check_for_downloadable_update(None).unwrap());
        assert_eq!(super::update(None).unwrap(), UpdateStatus::UpdateInstalled);
        assert!(GETS.lock().unwrap().is_empty());
        assert!(super::next_boot_patch_assets_dir()
            .unwrap()
            .unwrap()
            .ends_with(std::path::Path::new("patches/1/assets")));
        assert_eq!(asset(), BLOB);
        assert_eq!(super::update(None).unwrap(), UpdateStatus::NoUpdate);

        set_offer(3, "", M3H, "");
        assert_eq!(err(), UpdateError::CorruptPatch);
        assert!(!tmp.path().join("patches/3/assets").exists());
        assert_eq!(super::update(None).unwrap(), UpdateStatus::UpdateIsBadPatch);

        let sig_tmp = TempDir::new().unwrap();
        let pk = crate::updater::tests::TEST_PUBLIC_KEY;
        init_for_testing_with_yaml(&sig_tmp, None, &format!("\npatch_public_key: {pk}"));
        hooks();
        set_offer(1, "", M1H, r#","hash_signature":"bad-sig""#);
        assert_eq!(err(), UpdateError::InvalidSignature);
        assert!(GETS.lock().unwrap().is_empty());

        let code = format!(
            r#""download_url":"http://c/2/p","hash":"{}","hash_signature":"{}","#,
            crate::updater::tests::HELLO_TESTS_HASH,
            crate::updater::tests::HELLO_TESTS_SIGNATURE,
        );
        set_offer(2, &code, M1H, r#","hash_signature":"bad-sig""#);
        assert_eq!(err(), UpdateError::InvalidSignature);
        assert!(GETS.lock().unwrap().is_empty());
        assert!(!super::check_for_downloadable_update(None).unwrap());
        assert_eq!(super::update(None).unwrap(), UpdateStatus::UpdateIsBadPatch);
        set_offer(2, &code, M1H, r#","hash_signature":"other-sig""#);
        assert!(super::check_for_downloadable_update(None).unwrap());
        assert_eq!(err(), UpdateError::InvalidSignature);
    }
}

/// A process killed at any step of an update must leave state the next
/// launch recovers from: the patch installed with the right bytes, never a
/// download stuck resuming past its end and never a good patch marked bad.
///
/// Each launch runs in a child process (this test binary, re-run on
/// `crash_point_child`) that can abort at crash point N, so nothing after
/// that step runs, as with `kill -9`. N counts up from 1 until a launch
/// finishes without reaching N, so every crash point, including ones added
/// later, is covered without a list to maintain.
#[cfg(test)]
mod crash_point_tests {
    use super::resume_edge_case_tests::{PATCH_BYTES, PATCH_HASH};
    use crate::crash_point::CRASH_AT_ENV;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::Path;

    const DIR_ENV: &str = "SHOREBIRD_TEST_CRASH_DIR";
    const URL_ENV: &str = "SHOREBIRD_TEST_CRASH_URL";
    const ETAG: &str = "\"patch-1\"";

    /// Serves PATCH_BYTES at any path, honoring Range and If-Range as a CDN
    /// does. Returns the patch URL.
    fn start_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/patch/1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = answer(stream);
            }
        });
        url
    }

    fn answer(mut stream: TcpStream) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let (mut range, mut if_range) = (None, None);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("range: bytes=") {
                range = v.trim().trim_end_matches('-').parse::<usize>().ok();
            } else if lower.starts_with("if-range:") {
                if_range = Some(line["if-range:".len()..].trim().to_string());
            }
        }
        let size = PATCH_BYTES.len();
        let range = range.filter(|_| if_range.as_deref().is_none_or(|e| e == ETAG));
        let (head, body): (String, &[u8]) = match range {
            Some(start) if start >= size => (
                format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\n"
                ),
                &[],
            ),
            Some(start) => (
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{size}\r\nContent-Length: {}\r\nETag: {ETAG}\r\n",
                    size - 1,
                    size - start
                ),
                &PATCH_BYTES[start..],
            ),
            None => (
                format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nETag: {ETAG}\r\n"),
                &PATCH_BYTES[..],
            ),
        };
        stream.write_all(format!("{head}Connection: close\r\n\r\n").as_bytes())?;
        stream.write_all(body)
    }

    /// One app launch that runs an update, when a parent test starts this
    /// binary on this test. Run directly, it does nothing.
    #[test]
    fn crash_point_child() {
        let Ok(dir) = std::env::var(DIR_ENV) else {
            return;
        };
        let dir = Path::new(&dir);
        crate::test_utils::write_fake_apk(
            dir.join("base.apk").to_str().unwrap(),
            "hello world".as_bytes(),
        );
        crate::updater::tests::init_for_testing_at(dir, None, "");
        crate::network::testing_set_network_hooks(
            |_url, _request| {
                Ok(crate::network::PatchCheckResponse {
                    patch_available: true,
                    patch: Some(crate::Patch::code(
                        1,
                        std::env::var(URL_ENV).unwrap(),
                        PATCH_HASH,
                    )),
                    rolled_back_patch_numbers: None,
                })
            },
            crate::network::download_to_path_default,
            |_url, _event| Ok(()),
        );
        let result = crate::update(None);
        println!("UPDATE_RESULT={result:?}");
    }

    struct Launch {
        /// The crash point it stopped at, if it reached the one asked for.
        crashed_at: Option<String>,
        result: String,
        log: String,
    }

    fn launch(dir: &Path, url: &str, crash_at: Option<usize>) -> Launch {
        let path = module_path!();
        let test = format!(
            "{}::crash_point_child",
            path.split_once("::").map_or(path, |(_, rest)| rest)
        );
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(DIR_ENV, dir)
            .env(URL_ENV, url)
            .env_remove(CRASH_AT_ENV);
        if let Some(n) = crash_at {
            cmd.env(CRASH_AT_ENV, n.to_string());
        }
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let crashed_at = stderr
            .lines()
            .find(|l| l.starts_with("crash point"))
            .map(str::to_string);
        assert_eq!(
            crashed_at.is_none(),
            out.status.success(),
            "a launch must either finish or stop at its crash point:\n{stderr}"
        );
        let result = stdout
            .lines()
            .find(|l| l.contains("UPDATE_RESULT="))
            .unwrap_or("no result")
            .to_string();
        Launch {
            crashed_at,
            result,
            log: format!("{stdout}{stderr}"),
        }
    }

    /// Checks a launch that ran to the end left the patch installed.
    fn assert_installed(dir: &Path, launch: &Launch, history: &str) {
        assert!(
            launch.result.contains("UPDATE_RESULT=Ok(UpdateInstalled)")
                || launch.result.contains("UPDATE_RESULT=Ok(NoUpdate)"),
            "after {history}, the next launch didn't install the patch: {}",
            launch.result
        );
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("patches/1/state.json")).unwrap())
                .unwrap();
        assert_eq!(state["kind"], "Installed", "after {history}: state {state}");
        let left: Vec<String> = std::fs::read_dir(dir.join("patches/1"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("dlc.vmcode.") || n.starts_with("assets."))
            .collect();
        assert!(left.is_empty(), "after {history}: left behind {left:?}");
        assert_eq!(
            crate::cache::hash_file(dir.join("patches/1/dlc.vmcode")).unwrap(),
            PATCH_HASH,
            "after {history}: wrong installed bytes"
        );
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let dest = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &dest);
            } else {
                std::fs::copy(entry.path(), dest).unwrap();
            }
        }
    }

    /// Kills a launch from `seed`'s state at every crash point in turn. With
    /// `kill_recovery`, kills the launch after each of those at every point
    /// too, before a last launch that must install.
    /// `expect_log`: lines the launch without a crash must log, to show the
    /// seeded state takes the path the test means to cover.
    fn every_point(seed: &dyn Fn(&Path, &str), kill_recovery: bool, expect_log: &[&str]) -> usize {
        let url = start_server();
        let mut n = 1;
        loop {
            let first = tempfile::TempDir::new().unwrap();
            seed(first.path(), &url);
            let crashed = launch(first.path(), &url, Some(n));
            let Some(step) = crashed.crashed_at else {
                assert_installed(first.path(), &crashed, "a launch without a crash");
                for line in expect_log {
                    assert!(
                        crashed.log.contains(line),
                        "never logged {line:?}:\n{}",
                        crashed.log
                    );
                }
                return n - 1;
            };
            if !kill_recovery {
                let next = launch(first.path(), &url, None);
                assert_installed(first.path(), &next, &step);
            } else {
                let mut m = 1;
                loop {
                    let dir = tempfile::TempDir::new().unwrap();
                    copy_dir(first.path(), dir.path());
                    let second = launch(dir.path(), &url, Some(m));
                    let Some(second_step) = second.crashed_at else {
                        assert_installed(dir.path(), &second, &step);
                        break;
                    };
                    let last = launch(dir.path(), &url, None);
                    assert_installed(dir.path(), &last, &format!("{step}, then {second_step}"));
                    m += 1;
                }
            }
            n += 1;
        }
    }

    /// Seeds patch 1 as `Downloading` with `bytes` of the download on disk:
    /// state as an earlier launch left it.
    fn seed_downloading(dir: &Path, state: serde_json::Value, bytes: &[u8]) {
        // Without the app's state file a launch starts from nothing.
        std::fs::write(
            dir.join("state.json"),
            serde_json::json!({
                "client_id": "00000000-0000-4000-8000-000000000001",
                "release_version": "1.0.0+1",
                "queued_events": [],
            })
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("patches/1")).unwrap();
        std::fs::write(dir.join("patches/1/state.json"), state.to_string()).unwrap();
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        std::fs::write(dir.join("downloads/1"), bytes).unwrap();
    }

    fn downloading(url: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut state = serde_json::json!({
            "kind": "Downloading",
            "url": url,
            "hash": PATCH_HASH,
            "signature": null,
        });
        state
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        state
    }

    #[test]
    fn every_crash_point_recovers_even_if_the_recovery_is_killed() {
        let points = every_point(&|_, _| {}, true, &[]);
        assert!(points > 10, "too few crash points ({points}) to be real");
        eprintln!("covered {points} crash points");
    }

    // Rule 4: a 416 discards the file and downloads again in the same
    // attempt. Kill that restarted download at every point.
    #[test]
    fn every_crash_point_in_a_download_restarted_by_416_recovers() {
        every_point(
            &|dir, url| {
                // A whole file with no recorded size, as an older updater
                // left it: the resume from its end gets a 416.
                seed_downloading(dir, downloading(url, serde_json::json!({})), &PATCH_BYTES);
            },
            false,
            &["Server can't resume from byte 31 (416)"],
        );
    }

    // An If-Range that no longer matches gets the whole object as a 200.
    // Kill that restarted download at every point.
    #[test]
    fn every_crash_point_in_a_download_restarted_by_if_range_mismatch_recovers() {
        every_point(
            &|dir, url| {
                seed_downloading(
                    dir,
                    downloading(
                        url,
                        serde_json::json!({
                            "expected_size": PATCH_BYTES.len(),
                            "validator": "\"old\"",
                        }),
                    ),
                    b"stale bytes",
                );
            },
            false,
            &["Resuming download from byte 11"],
        );
    }
}
