// This file handles the global config for the updater library.
use crate::network::NetworkHooks;

use crate::updater::AppConfig;
use crate::yaml::{PatchVerificationMode, YamlConfig};
use crate::{ExternalFileProvider, UpdateError};
use std::path::PathBuf;

use anyhow::{bail, Result};
use std::sync::{Arc, Mutex};

// cbindgen looks for const, ignore these so it doesn't warn about them.

/// cbindgen:ignore
#[cfg(test)]
const DEFAULT_BASE_URL: &str = "DEFAULT_BASE_URL should be mocked using mockito::Server";

/// cbindgen:ignore
#[cfg(not(test))]
const DEFAULT_BASE_URL: &str = "https://api.shorebird.dev";

/// cbindgen:ignore
const DEFAULT_CHANNEL: &str = "stable";

fn global_config() -> &'static Mutex<Option<UpdateConfig>> {
    static INSTANCE: Mutex<Option<UpdateConfig>> = Mutex::new(None);
    &INSTANCE
}

/// Session-scoped patch number this process is using. Set by
/// `report_launch_start` from the next-boot patch at that moment, read
/// by `updater::running_patch()` (surfaced to Dart as
/// `shorebird_current_boot_patch_number`). Lives outside the on-disk
/// `PatchesState` because it tracks running state, not bootable-patch
/// metadata: it must survive a server-driven rollback of the running
/// patch (the process is still using it) and must reset to `None` on
/// every fresh process start. `report_launch_start` is called by
/// flutter_engine before `dart:ffi` is available, so the `None` window
/// before launch start is not observable from Dart.
fn global_running_patch() -> &'static Mutex<Option<usize>> {
    static INSTANCE: Mutex<Option<usize>> = Mutex::new(None);
    &INSTANCE
}

pub fn running_patch_number() -> Option<usize> {
    *global_running_patch()
        .lock()
        .expect("Failed to acquire running_patch lock.")
}

/// Whether this process has reported its launch's outcome (success or
/// failure). Session-scoped, like the running patch. Once set, resumed arms
/// nothing: no later report would clear it.
static LAUNCH_OUTCOME_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn launch_outcome_reported() -> bool {
    LAUNCH_OUTCOME_REPORTED.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn set_launch_outcome_reported() {
    LAUNCH_OUTCOME_REPORTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn set_running_patch_number(patch_number: Option<usize>) {
    *global_running_patch()
        .lock()
        .expect("Failed to acquire running_patch lock.") = patch_number;
    crate::crash_reporting::set_active_patch_number(patch_number.unwrap_or(0) as u32);
}

/// Unit tests should call this to reset the config between tests.
/// Also exposed (via the `test-hooks` Cargo feature) to the
/// `library_test_hooks` cdylib so Dart-side integration tests can reset
/// state between scenarios without spawning a subprocess.
#[cfg(any(test, feature = "test-hooks"))]
pub fn testing_reset_config() {
    // A flush left over from the last test would read and send this one's
    // queue.
    crate::updater::testing_wait_for_event_flushes();
    with_config_mut(|config| {
        *config = None;
    });
    set_running_patch_number(None);
    LAUNCH_OUTCOME_REPORTED.store(false, std::sync::atomic::Ordering::SeqCst);
    crate::updater::testing_reset_unreadable_state();
    crate::crash_reporting::reset_for_test();
    crate::boot_watch::reset_for_test();
}

pub fn check_initialized_and_call<F, R>(
    f: F,
    maybe_config: &Option<UpdateConfig>,
) -> anyhow::Result<R>
where
    F: FnOnce(&UpdateConfig) -> anyhow::Result<R>,
{
    match maybe_config {
        Some(config) => f(config),
        None => anyhow::bail!(UpdateError::ConfigNotInitialized),
    }
}

pub fn with_config<F, R>(f: F) -> anyhow::Result<R>
where
    F: FnOnce(&UpdateConfig) -> anyhow::Result<R>,
{
    // expect() here should be OK, it's job is to propagate a panic across
    // threads if the lock is poisoned.
    let lock = global_config()
        .lock()
        .expect("Failed to acquire updater lock.");
    check_initialized_and_call(f, &lock)
}

pub fn with_config_mut<F, R>(f: F) -> R
where
    F: FnOnce(&mut Option<UpdateConfig>) -> R,
{
    let mut lock = global_config()
        .lock()
        .expect("Failed to acquire updater lock.");
    f(&mut lock)
}

// The config passed into init.  This is immutable once set and copyable.
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    pub storage_dir: PathBuf,
    pub download_dir: PathBuf,
    pub auto_update: bool,
    pub crash_reporting: bool,
    pub channel: String,
    pub app_id: String,
    /// The release this build belongs to: the version baked into
    /// shorebird.yaml (add-to-app modules), else the host app's version.
    /// Patches are keyed on it.
    pub release_version: String,
    /// The host app's version as the platform reports it. Equal to
    /// `release_version` unless shorebird.yaml carries a release version.
    pub host_version: String,
    /// The host app's bundle identifier, when the engine knows it.
    pub host_bundle_id: Option<String>,
    pub libapp_path: PathBuf,
    pub base_url: String,
    pub network_hooks: NetworkHooks,
    pub file_provider: Arc<dyn ExternalFileProvider>,
    pub patch_public_key: Option<String>,
    pub patch_verification: PatchVerificationMode,
}

impl UpdateConfig {
    /// The host version to send to the server: `None` when it equals the
    /// release version, which the server assumes when the field is absent.
    /// So a full app's requests are unchanged; only an add-to-app module
    /// with a baked release version sends it.
    pub fn reported_host_version(&self) -> Option<String> {
        (self.host_version != self.release_version).then(|| self.host_version.clone())
    }
}

/// Returns Ok if the config was set successfully, Err if it was already set.
pub fn set_config(
    app_config: AppConfig,
    file_provider: Box<dyn ExternalFileProvider>,
    libapp_path: PathBuf,
    yaml: &YamlConfig,
    network_hooks: NetworkHooks,
) -> Result<()> {
    with_config_mut(|config: &mut Option<UpdateConfig>| {
        if config.is_some() {
            // This previously returned an error, but this happens regularly
            // with apps that use Firebase Messaging, and logging it as an error
            // has caused confusion.
            bail!("Updater already initialized, ignoring second shorebird_init call.");
        }

        let mut code_cache_path = std::path::PathBuf::from(&app_config.code_cache_dir);
        code_cache_path.push("downloads");
        let download_dir = code_cache_path;

        let new_config = UpdateConfig {
            storage_dir: std::path::PathBuf::from(app_config.app_storage_dir),
            download_dir,
            channel: yaml
                .channel
                .as_deref()
                .unwrap_or(DEFAULT_CHANNEL)
                .to_owned(),
            auto_update: yaml.auto_update.unwrap_or(true),
            crash_reporting: yaml.crash_reporting.unwrap_or(false),
            app_id: yaml.app_id.to_string(),
            release_version: yaml
                .release_version
                .clone()
                .unwrap_or_else(|| app_config.release_version.clone()),
            host_version: app_config.release_version,
            host_bundle_id: app_config.host_bundle_id,
            libapp_path,
            base_url: yaml
                .base_url
                .as_deref()
                .unwrap_or(DEFAULT_BASE_URL)
                .to_owned(),
            network_hooks,
            file_provider: Arc::from(file_provider),
            patch_public_key: yaml.patch_public_key.to_owned(),
            patch_verification: yaml.patch_verification.unwrap_or_default(),
        };
        shorebird_debug!("Updater configured with: {:?}", new_config);
        *config = Some(new_config);

        Ok(())
    })
}

// Arch/Platform names need to be kept in sync with the shorebird cli.
pub fn current_arch() -> &'static str {
    #[cfg(target_arch = "x86")]
    static ARCH: &str = "x86";
    #[cfg(target_arch = "x86_64")]
    static ARCH: &str = "x86_64";
    #[cfg(target_arch = "aarch64")]
    static ARCH: &str = "aarch64";
    #[cfg(target_arch = "arm")]
    static ARCH: &str = "arm";
    ARCH
}

pub fn current_platform() -> &'static str {
    #[cfg(target_os = "macos")]
    static PLATFORM: &str = "macos";
    #[cfg(target_os = "linux")]
    static PLATFORM: &str = "linux";
    #[cfg(target_os = "windows")]
    static PLATFORM: &str = "windows";
    #[cfg(target_os = "android")]
    static PLATFORM: &str = "android";
    #[cfg(target_os = "ios")]
    static PLATFORM: &str = "ios";
    PLATFORM
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::set_config;
    use crate::{network::NetworkHooks, testing_reset_config, AppConfig, ExternalFileProvider};
    use anyhow::Result;
    use serial_test::serial;

    #[derive(Debug, Clone)]
    pub struct FakeExternalFileProvider {}
    impl ExternalFileProvider for FakeExternalFileProvider {
        fn open(&self) -> anyhow::Result<Box<dyn crate::ReadSeek>> {
            Ok(Box::new(std::io::Cursor::new(vec![])))
        }
    }

    fn fake_app_config() -> AppConfig {
        AppConfig {
            app_storage_dir: "/tmp".to_string(),
            code_cache_dir: "/tmp".to_string(),
            release_version: "1.0.0".to_string(),
            host_bundle_id: None,
            original_libapp_paths: vec!["libapp.so".to_string()],
        }
    }

    fn fake_yaml() -> crate::yaml::YamlConfig {
        crate::yaml::YamlConfig {
            app_id: "fake_app_id".to_string(),
            channel: Some("fake_channel".to_string()),
            auto_update: Some(true),
            crash_reporting: None,
            base_url: Some("fake_base_url".to_string()),
            patch_public_key: None,
            patch_verification: None,
            release_version: None,
        }
    }

    // These tests are serial because they modify global state.
    #[serial]
    #[test]
    fn set_config_correctly_sets_values() -> Result<()> {
        testing_reset_config();

        set_config(
            AppConfig {
                app_storage_dir: "/app_storage".to_string(),
                code_cache_dir: "/code_cache".to_string(),
                release_version: "1.0.0".to_string(),
                host_bundle_id: None,
                original_libapp_paths: vec!["libapp.so".to_string()],
            },
            Box::new(FakeExternalFileProvider {}),
            "first_path".into(),
            &crate::yaml::YamlConfig {
                app_id: "fake_app_id".to_string(),
                channel: Some("fake_channel".to_string()),
                auto_update: Some(true),
                crash_reporting: Some(true),
                base_url: Some("fake_base_url".to_string()),
                patch_public_key: Some("patch_public_key".to_string()),
                patch_verification: None,
                release_version: None,
            },
            NetworkHooks::default(),
        )?;

        let config = super::with_config(|config| Ok(config.clone())).unwrap();
        assert_eq!(config.storage_dir, PathBuf::from("/app_storage"));
        assert_eq!(
            config.download_dir,
            PathBuf::from("/").join("code_cache").join("downloads")
        );
        assert!(config.auto_update);
        assert!(config.crash_reporting);
        assert_eq!(config.channel, "fake_channel");
        assert_eq!(config.app_id, "fake_app_id");
        assert_eq!(config.release_version, "1.0.0");
        assert_eq!(config.libapp_path.to_str(), Some("first_path"));
        assert_eq!(config.base_url, "fake_base_url");
        // We should also validate network hooks here
        assert_eq!(
            config.patch_public_key,
            Some("patch_public_key".to_string())
        );

        Ok(())
    }

    // These tests are serial because they modify global state.
    #[serial]
    #[test]
    fn set_config_returns_err_on_subsequent_calls() -> Result<()> {
        testing_reset_config();

        assert!(set_config(
            fake_app_config(),
            Box::new(FakeExternalFileProvider {}),
            "first_path".into(),
            &fake_yaml(),
            NetworkHooks::default(),
        )
        .is_ok());

        assert!(set_config(
            fake_app_config(),
            Box::new(FakeExternalFileProvider {}),
            "second_path".into(),
            &fake_yaml(),
            NetworkHooks::default(),
        )
        .is_err());

        let config = super::with_config(|config| Ok(config.clone())).unwrap();
        assert_eq!(config.libapp_path.to_str(), Some("first_path"));

        Ok(())
    }

    #[serial]
    #[test]
    fn release_version_is_host_version_without_yaml_release_version() -> Result<()> {
        testing_reset_config();
        set_config(
            AppConfig {
                host_bundle_id: Some("com.example.host".to_string()),
                ..fake_app_config()
            },
            Box::new(FakeExternalFileProvider {}),
            "libapp.so".into(),
            &fake_yaml(),
            NetworkHooks::default(),
        )?;
        let config = super::with_config(|config| Ok(config.clone())).unwrap();
        assert_eq!(config.release_version, "1.0.0");
        assert_eq!(config.host_version, "1.0.0");
        assert_eq!(config.host_bundle_id.as_deref(), Some("com.example.host"));
        assert_eq!(config.reported_host_version(), None);
        Ok(())
    }

    #[serial]
    #[test]
    fn yaml_release_version_replaces_host_version() -> Result<()> {
        testing_reset_config();
        set_config(
            fake_app_config(),
            Box::new(FakeExternalFileProvider {}),
            "libapp.so".into(),
            &crate::yaml::YamlConfig {
                release_version: Some("module-7".to_string()),
                ..fake_yaml()
            },
            NetworkHooks::default(),
        )?;
        let config = super::with_config(|config| Ok(config.clone())).unwrap();
        assert_eq!(config.release_version, "module-7");
        assert_eq!(config.host_version, "1.0.0");
        assert_eq!(config.reported_host_version(), Some("1.0.0".to_string()));
        assert!(!config.crash_reporting);
        Ok(())
    }
}
