//! Per-patch lifecycle state machine.
//!
//! Replaces the scattered storage of patch state across `download_state.rs`
//! sidecars, the bare files in `downloads/`, and the `next_boot_patch` /
//! `last_booted_patch` / `known_bad_patches` fields of `PatchesState`.
//!
//! On-disk layout (per release):
//!   {state_root}/
//!     pointers.json                  # ReleasePointers
//!     patches/
//!       {N}/
//!         state.json                 # PatchState
//!         dlc.vmcode                 # installed artifact (Installed only)
//!     installing-{N}-{pid}-{nonce}/  # one install attempt's private files
//!       dlc.vmcode, assets/          # moved into patches/{N}/ by rename
//!   {download_root}/
//!     {N}                            # compressed bytes (Downloading/Downloaded)
//!
//! `state_root` is the persistent app-storage directory; `download_root`
//! is the OS-managed cache directory (e.g. iOS `NSCachesDirectory`).
//! Putting the compressed download bytes in cache lets the OS evict
//! them under storage pressure — `decide_start` falls back to `Fresh`
//! when the file is gone, costing a redownload but no data loss.
//!
//! state.json is the source of truth for "what state is patch N in?" and
//! survives within a release as a tombstone for `Bad` patches even after
//! their artifact files are removed. Everything under `patches/` is wiped
//! on release-version change; `download_root` is also wiped at that
//! point (see `UpdaterState::create_new_and_save`).
//!
//! Mutations are exposed as two operations on top of the raw read/write:
//!   - `mark_bad(n, reason)` writes a Bad tombstone and deletes artifact
//!     files (sugar over `write_state` + `cleanup`).
//!   - `cleanup(n)` is state-aware: keeps the tombstone if the patch is
//!     already Bad, otherwise removes the patch directory entirely.
//!
//! Callers never pick between "delete tombstone" and "preserve tombstone";
//! the state on disk decides. See the design notes that led here in
//! shorebirdtech/shorebird#3737.
//!
//! The session-scoped "what patch is the engine currently executing"
//! signal lives in `config.rs` as `running_patch`, not here — it's not
//! persisted across launches and is set from `report_launch_start`
//! before any lifecycle transitions happen. `shorebird_current_boot_patch_number`
//! reads that, not anything in this module.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::{asset_manifest, disk_io, signing};
use crate::file_errors::{FileOperation, IoResultExt};
use crate::yaml::PatchVerificationMode;

const PATCHES_DIR: &str = "patches";
const PATCH_STATE_FILE: &str = "state.json";
const POINTERS_FILE: &str = "pointers.json";
const ASSETS_DIR: &str = "assets";
const ARTIFACT_FILE: &str = "dlc.vmcode";
const INSTALL_DIR_PREFIX: &str = "installing-";

/// How old an install directory must be before launch cleanup removes it.
/// A killed install leaves its directory behind; one still running elsewhere
/// is younger than this. Removing a running one costs only that attempt (its
/// rename then fails with an I/O error, which retries), so this bounds wasted
/// work, not correctness.
const STALE_INSTALL_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

/// Per-patch lifecycle state. Persisted at `{root}/patches/{N}/state.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind")]
pub enum PatchState {
    /// Compressed bytes are partially on disk. The current bytes-on-disk
    /// count is read from the `download` file at resume time — the state
    /// records "we're mid-download for this url+hash", plus what the
    /// server said about the object once its response headers arrived.
    ///
    /// `hash`/`signature` here are *comparators*, not trusted values.
    /// `decide_start` checks them against the server's freshly-delivered
    /// hash for this number; a mismatch (e.g. a server-side reupload
    /// under the same patch number) discards the prior bytes and
    /// restarts. A tampered on-disk hash just causes a redownload.
    Downloading {
        url: String,
        hash: String,
        signature: Option<String>,
        /// The object's full size, from `Content-Length` (200) or
        /// `Content-Range` (206), recorded when the response headers
        /// arrive. A file on disk of exactly this size is complete, however
        /// the attempt that wrote it ended. `None` before any response, or
        /// in state written by updaters before this field existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_size: Option<u64>,
        /// Sent back as `If-Range` when resuming, so a changed object comes
        /// back whole instead of as a mismatched range: the response's strong
        /// `ETag`, else its `Last-Modified`. Never a weak `ETag`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        validator: Option<String>,
    },
    /// Compressed bytes are fully on disk and the size matches what we
    /// recorded after the download completed. Bytes are untrusted until
    /// install validates them (inflate + check_hash).
    ///
    /// As with `Downloading`, `hash`/`signature` are comparators only.
    /// `record_install_complete` carries `signature` forward into
    /// `Installed`, where Strict-mode boot validation re-verifies it
    /// against the on-disk artifact's freshly-recomputed hash.
    Downloaded {
        url: String,
        hash: String,
        signature: Option<String>,
        size: u64,
    },
    /// `dlc.vmcode` is present; the patch is bootable.
    ///
    /// `hash` is intentionally absent. Install-time validation
    /// (`check_hash` against the server-fresh hash held in memory)
    /// has already happened, and we don't trust a hash we'd have to
    /// re-read from disk to redo that check. Strict-mode boot
    /// validation recomputes the artifact's hash from bytes and feeds
    /// it to `check_signature` — `signature` is enough.
    Installed {
        signature: Option<String>,
        size: u64,
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        has_code_artifact: bool,
    },
    /// Tombstone. The patch will not be re-attempted within this release.
    /// Optional fields preserve what we knew about the patch for diagnostics
    /// and for the `PatchInstallFailure` event we queue.
    Bad {
        reason: BadReason,
        hash: Option<String>,
        signature: Option<String>,
        size: Option<u64>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum BadReason {
    /// Boot started but never recorded success — process crashed during boot.
    BootCrash,
    /// `inflate` failed (zstd magic / decompression error).
    InvalidPatchBytes,
    /// Inflated bytes' hash didn't match the server-claimed hash.
    InstallHashMismatch,
    /// The offered signature was missing or did not verify against the
    /// app's `patch_public_key`. Unlike the other reasons, this condemns
    /// only the recorded (hash, signature) pair; see `decide_start`.
    InvalidSignature,
    /// `validate_patch_is_bootable` failed at boot time (size mismatch
    /// vs Installed.size, or signature failed in Strict mode).
    ValidationFailed,
}

/// Per-release pointers. Single document at `{root}/pointers.json`.
/// References patch numbers — the metadata for each lives in that patch's
/// `state.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleasePointers {
    /// Boot target on next launch. Must reference a patch in `Installed`.
    /// `None` means base release.
    pub next_boot_patch: Option<usize>,

    /// Most recent patch that successfully booted on a prior run. Used as
    /// a fallback target when `next_boot_patch` becomes invalid.
    pub last_booted_patch: Option<usize>,

    /// Boot-in-progress breadcrumb. Set at `record_boot_start` and again at
    /// `record_boot_resume`; cleared at `record_boot_pause`,
    /// `record_boot_success` and `record_boot_failure`. If still set on next
    /// init, the process died while booting the patch.
    pub currently_booting_patch: Option<usize>,

    /// Unix timestamp (seconds) when `currently_booting_patch` was set.
    pub boot_started_at: Option<u64>,
}

/// Per-release patch lifecycle and storage. Owns
/// `{state_root}/patches/`, `{state_root}/pointers.json`, and
/// `{download_root}/{N}` files for in-flight compressed downloads.
#[derive(Debug)]
pub struct PatchLifecycle {
    /// Persistent app-storage root. Holds `pointers.json` and
    /// `patches/{N}/{state.json,dlc.vmcode}`.
    state_root: PathBuf,
    /// OS-managed cache root. Holds `{N}` files for in-flight or
    /// completed compressed download bytes. The OS may evict these
    /// under storage pressure; `decide_start` recovers by falling
    /// back to `Fresh`.
    download_root: PathBuf,
    pointers: ReleasePointers,
}

impl PatchLifecycle {
    /// Loads the lifecycle from disk. `state_root` is the persistent
    /// app-storage dir; `download_root` is the OS-managed cache dir
    /// (typically `{code_cache_dir}/downloads`). Missing or
    /// unparseable `pointers.json` falls back to defaults; per-patch
    /// state files are read lazily.
    pub fn load_or_default(state_root: PathBuf, download_root: PathBuf) -> Self {
        let pointers_path = state_root.join(POINTERS_FILE);
        let pointers = if pointers_path.exists() {
            match disk_io::read(&pointers_path) {
                Ok(p) => p,
                Err(e) => {
                    shorebird_error!(
                        "Failed to read pointers from {:?}: {:?}; using defaults",
                        pointers_path,
                        e
                    );
                    ReleasePointers::default()
                }
            }
        } else {
            ReleasePointers::default()
        };
        Self {
            state_root,
            download_root,
            pointers,
        }
    }

    pub fn pointers(&self) -> &ReleasePointers {
        &self.pointers
    }

    /// Returns the on-disk state for patch `n`, or `None` if the patch has
    /// no record on disk (i.e. is in the conceptual "Unknown" state).
    pub fn read_state(&self, n: usize) -> Option<PatchState> {
        let path = self.state_path(n);
        if !path.exists() {
            return None;
        }
        match disk_io::read(&path) {
            Ok(state) => Some(state),
            Err(e) => {
                shorebird_error!("Failed to read state for patch {}: {:?}", n, e);
                None
            }
        }
    }

    /// Persists `state` for patch `n`. Creates the patch directory if
    /// needed. Atomic via `disk_io::write`.
    pub fn write_state(&self, n: usize, state: &PatchState) -> Result<()> {
        disk_io::write(state, &self.state_path(n))
    }

    /// Persists the current pointers.
    pub fn save_pointers(&self) -> Result<()> {
        disk_io::write(&self.pointers, &self.pointers_path())
    }

    /// Transitions patch `n` to `Bad{reason}`, preserving any prior
    /// hash/signature/size info as best-effort diagnostics. Then deletes
    /// the patch's artifact files (state.json stays as the tombstone).
    ///
    /// Write-then-cleanup ordering means a crash between the two leaves a
    /// tombstone with stale-but-unused artifact bytes — sweeping picks
    /// them up on the next `cleanup` call.
    ///
    /// Marking an already-Bad patch overwrites the `reason` field with
    /// the new one (the old hash/signature/size are preserved). In
    /// practice we don't double-fail patches — this just makes the
    /// behavior obvious if it ever happens.
    pub fn mark_bad(&self, n: usize, reason: BadReason) -> Result<()> {
        let (hash, signature, size) = match self.read_state(n) {
            Some(PatchState::Downloading {
                hash, signature, ..
            }) => {
                let size = self
                    .download_artifact_path(n)
                    .metadata()
                    .ok()
                    .map(|m| m.len());
                (Some(hash), signature, size)
            }
            Some(PatchState::Downloaded {
                hash,
                signature,
                size,
                ..
            }) => (Some(hash), signature, Some(size)),
            Some(PatchState::Installed {
                signature, size, ..
            }) => (None, signature, Some(size)),
            Some(PatchState::Bad {
                hash,
                signature,
                size,
                ..
            }) => (hash, signature, size),
            None => (None, None, None),
        };
        self.write_state(
            n,
            &PatchState::Bad {
                reason,
                hash,
                signature,
                size,
            },
        )?;
        self.cleanup(n)
    }

    /// State-aware retirement. If patch `n` is in `Bad`, the tombstone is
    /// preserved and only artifact files are removed. Otherwise the entire
    /// patch directory is removed. Idempotent — safe to call on patches
    /// that don't exist.
    pub fn cleanup(&self, n: usize) -> Result<()> {
        match self.read_state(n) {
            Some(PatchState::Bad { .. }) => self.delete_artifact_files(n),
            Some(_) | None => self.forget_dir(n),
        }
    }

    /// Removes the artifact files for patch `n` while preserving its
    /// `state.json` tombstone: everything under
    /// `{state_root}/patches/{N}/` except `state.json`, plus the
    /// compressed download at `{download_root}/{N}` if any.
    fn delete_artifact_files(&self, n: usize) -> Result<()> {
        self.delete_patch_files(n, true, false)
    }

    fn delete_patch_files(&self, n: usize, keep_state: bool, keep_assets: bool) -> Result<()> {
        let dir = self.patch_dir(n);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if (keep_state && name == PATCH_STATE_FILE) || (keep_assets && name == ASSETS_DIR) {
                    continue;
                }
                let path = entry.path();
                let result = if path.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                if let Err(e) = result {
                    shorebird_error!("Failed to remove {:?}: {:?}", path, e);
                }
            }
        }
        // Compressed download lives in the cache root, not the patch dir.
        let download = self.download_artifact_path(n);
        if download.exists() {
            if let Err(e) = std::fs::remove_file(&download) {
                shorebird_error!("Failed to remove {:?}: {:?}", download, e);
            }
        }
        Ok(())
    }

    /// Removes everything for patch `n`: `{state_root}/patches/{N}/`
    /// (including `state.json`) and `{download_root}/{N}`.
    fn forget_dir(&self, n: usize) -> Result<()> {
        let dir = self.patch_dir(n);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        let download = self.download_artifact_path(n);
        if download.exists() {
            if let Err(e) = std::fs::remove_file(&download) {
                shorebird_error!("Failed to remove {:?}: {:?}", download, e);
            }
        }
        Ok(())
    }

    /// Path the caller streams compressed download bytes to. Lives at
    /// `{download_root}/{N}` — flat layout under the OS-managed cache
    /// dir. Convenience wrapper around the free
    /// [`download_artifact_path`].
    pub fn download_artifact_path(&self, n: usize) -> PathBuf {
        download_artifact_path(&self.download_root, n)
    }

    /// Path of the installed (inflated) artifact. Lives at
    /// `{state_root}/patches/{N}/dlc.vmcode`. Convenience wrapper
    /// around the free [`installed_artifact_path`].
    pub fn installed_artifact_path(&self, n: usize) -> PathBuf {
        installed_artifact_path(&self.state_root, n)
    }

    /// Root directory for installed patch assets (`{state_root}/patches/{N}/assets`).
    pub fn installed_assets_dir(&self, n: usize) -> PathBuf {
        installed_assets_dir(&self.state_root, n)
    }

    /// Root directory for installed patch assets (`{state_root}/patches/{N}/assets`)
    /// when patch `n` carries an installed asset manifest and files tree.
    pub fn installed_assets_root(&self, n: usize) -> Option<PathBuf> {
        let assets_dir = self.installed_assets_dir(n);
        let files_dir = asset_manifest::asset_files_path(&assets_dir);
        (asset_manifest::manifest_path(&assets_dir).is_file() && files_dir.is_dir())
            .then_some(assets_dir)
    }

    fn patches_root(&self) -> PathBuf {
        self.state_root.join(PATCHES_DIR)
    }

    fn patch_dir(&self, n: usize) -> PathBuf {
        self.patches_root().join(n.to_string())
    }

    fn state_path(&self, n: usize) -> PathBuf {
        self.patch_dir(n).join(PATCH_STATE_FILE)
    }

    fn pointers_path(&self) -> PathBuf {
        self.state_root.join(POINTERS_FILE)
    }
}

/// Path the caller streams compressed download bytes to. Lives at
/// `{download_root}/{N}` (flat under the OS-managed cache dir). Free
/// function so callers in `update_internal` can compute it without
/// holding a lifecycle handle.
pub fn download_artifact_path(download_root: &Path, n: usize) -> PathBuf {
    download_root.join(n.to_string())
}

/// Path of the installed (inflated) artifact. Lives at
/// `{state_root}/patches/{N}/dlc.vmcode`. See [`download_artifact_path`]
/// for why this is a free function rather than only a method.
pub fn installed_artifact_path(state_root: &Path, n: usize) -> PathBuf {
    state_root
        .join(PATCHES_DIR)
        .join(n.to_string())
        .join(ARTIFACT_FILE)
}

/// Creates a directory, under `state_root` (so its contents move into
/// `patches/` by rename), that only this install attempt of patch `n`
/// writes. Its layout is a patch directory's: see [`staged_artifact_path`]
/// and [`staged_assets_dir`].
pub fn create_install_dir(state_root: &Path, n: usize) -> std::io::Result<PathBuf> {
    let dir = state_root.join(format!(
        "{INSTALL_DIR_PREFIX}{n}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Where an install in `install_dir` writes the inflated artifact.
pub fn staged_artifact_path(install_dir: &Path) -> PathBuf {
    install_dir.join(ARTIFACT_FILE)
}

/// Where an install in `install_dir` writes the patch's assets.
pub fn staged_assets_dir(install_dir: &Path) -> PathBuf {
    install_dir.join(ASSETS_DIR)
}

/// Root directory for installed patch assets (`{state_root}/patches/{N}/assets`).
pub fn installed_assets_dir(state_root: &Path, n: usize) -> PathBuf {
    state_root
        .join(PATCHES_DIR)
        .join(n.to_string())
        .join(ASSETS_DIR)
}

/// What `update_internal` should do when starting work on a patch.
///
/// Returned by [`PatchLifecycle::decide_start`] after inspecting the
/// patch's current on-disk state. The caller uses this to decide whether
/// to send a fresh GET, a Range GET, skip the network entirely, or bail.
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadAction {
    /// No usable prior bytes — start a fresh download. The caller should
    /// `record_download_started(...)` and issue a GET without a Range
    /// header.
    Fresh,
    /// Partial bytes from a matching prior attempt are on disk. The
    /// caller resumes from `offset` (the existing partial file size)
    /// and issues a GET with `Range: bytes={offset}-`, plus `If-Range`
    /// when the object's `validator` is known.
    Resume {
        offset: u64,
        validator: Option<String>,
    },
    /// Bytes for this exact url+hash are fully on disk. Skip the network
    /// request entirely and proceed to install.
    Complete,
    /// The patch is installed on disk but isn't `next_boot_patch` (the
    /// device moved to another patch since installing it, e.g. by
    /// switching tracks). Skip the network request and make it the
    /// next-boot patch again.
    Reselect,
    /// The patch is in a terminal state and shouldn't be re-fetched.
    Skip(SkipReason),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SkipReason {
    /// Already installed and already `next_boot_patch`; the update
    /// returns NoUpdate, since there is nothing left to do.
    AlreadyInstalled,
    /// Tombstoned in this release. Subsequent attempts short-circuit.
    KnownBad,
}

impl PatchLifecycle {
    /// Decide what to do when the server offers patch `n`. Reads the
    /// on-disk state and matches it against the server's `url` + `hash`.
    /// A mismatch on either field discards the prior state — the patch
    /// was deleted and re-uploaded with the same number, or routed
    /// through a different CDN URL, and the prior bytes can't be
    /// trusted.
    pub fn decide_start(
        &self,
        n: usize,
        url: &str,
        hash: &str,
        signature: Option<&str>,
    ) -> DownloadAction {
        // For Downloading/Downloaded, the on-disk file is the source
        // of truth for "how many bytes do we have." The state itself
        // just records the url/hash/signature so we can detect a
        // server change since the prior attempt. The signature is part
        // of the offer: it is checked against this offer before download
        // and carried into `Installed`, so a prior attempt recorded under
        // a different signature starts over.
        let download_path = self.download_artifact_path(n);
        let same_offer = |prior_url: &str, prior_hash: &str, prior_sig: Option<&str>| {
            prior_url == url && prior_hash == hash && prior_sig == signature
        };
        match self.read_state(n) {
            None => DownloadAction::Fresh,
            Some(PatchState::Downloading {
                url: prior_url,
                hash: prior_hash,
                signature: prior_sig,
                expected_size,
                validator,
            }) if same_offer(&prior_url, &prior_hash, prior_sig.as_deref()) => {
                let on_disk = match std::fs::metadata(&download_path) {
                    Ok(meta) => meta.len(),
                    Err(_) => return DownloadAction::Fresh,
                };
                match expected_size {
                    // Every byte is on disk; the attempt that wrote them
                    // ended before recording it (the process was killed,
                    // the state write failed, or the transport reported an
                    // error after the last byte). Install's hash check
                    // judges the bytes.
                    Some(size) if on_disk == size => DownloadAction::Complete,
                    _ if on_disk == 0 => DownloadAction::Fresh,
                    _ => DownloadAction::Resume {
                        offset: on_disk,
                        validator,
                    },
                }
            }
            Some(PatchState::Downloading { .. }) => DownloadAction::Fresh,
            Some(PatchState::Downloaded {
                url: prior_url,
                hash: prior_hash,
                signature: prior_sig,
                size,
            }) if same_offer(&prior_url, &prior_hash, prior_sig.as_deref()) => {
                // A file cut short after `Downloaded` was recorded would
                // fail install's hash check and tombstone a good patch.
                match std::fs::metadata(&download_path) {
                    Ok(meta) if meta.len() == size => DownloadAction::Complete,
                    _ => DownloadAction::Fresh,
                }
            }
            Some(PatchState::Downloaded { .. }) => DownloadAction::Fresh,
            Some(PatchState::Installed { .. }) if self.pointers.next_boot_patch == Some(n) => {
                DownloadAction::Skip(SkipReason::AlreadyInstalled)
            }
            Some(PatchState::Installed { .. }) => DownloadAction::Reselect,
            // A signature refusal condemns only the exact (hash, signature)
            // pair refused, not the patch number: anyone able to send a bad
            // offer could otherwise block the genuine patch N on this device.
            Some(PatchState::Bad {
                reason: BadReason::InvalidSignature,
                hash: bad_hash,
                signature: bad_sig,
                ..
            }) if bad_hash.as_deref() != Some(hash) || bad_sig.as_deref() != signature => {
                DownloadAction::Fresh
            }
            Some(PatchState::Bad { .. }) => DownloadAction::Skip(SkipReason::KnownBad),
        }
    }

    /// Records that the offer (`hash`, `signature`) for patch `n` failed
    /// signature verification: writes a `Bad{InvalidSignature}` tombstone
    /// carrying the refused pair (so `decide_start` skips only that pair)
    /// and removes any partial or complete download left by an earlier
    /// offer. `n` is never `Installed` here: `decide_start` skips the
    /// installed next-boot patch, and `reselect_installed_patch` uninstalls
    /// any other installed patch before downloading it again.
    pub fn record_signature_refused(
        &self,
        n: usize,
        hash: &str,
        signature: Option<&str>,
    ) -> Result<()> {
        self.write_state(
            n,
            &PatchState::Bad {
                reason: BadReason::InvalidSignature,
                hash: Some(hash.to_string()),
                signature: signature.map(String::from),
                size: None,
            },
        )?;
        self.cleanup(n)
    }

    /// Records that a download is starting (or restarting). The actual
    /// bytes-on-disk count comes from the `download` file at resume
    /// time; this just persists the url/hash/signature so a subsequent
    /// `decide_start` can match against the server's current offer.
    pub fn record_download_started(
        &self,
        n: usize,
        url: &str,
        hash: &str,
        signature: Option<&str>,
    ) -> Result<()> {
        self.write_state(
            n,
            &PatchState::Downloading {
                url: url.to_string(),
                hash: hash.to_string(),
                signature: signature.map(String::from),
                expected_size: None,
                validator: None,
            },
        )
    }

    /// Records what the server said about patch `n`'s object once its
    /// response headers arrive: its full size and its `If-Range` validator. Persisted
    /// before any body byte is written, so a file that reaches
    /// `expected_size` is known complete even if the process dies before
    /// [`Self::record_download_complete`].
    pub fn record_download_response(
        &self,
        n: usize,
        expected_size: Option<u64>,
        validator: Option<&str>,
    ) -> Result<()> {
        let Some(PatchState::Downloading {
            url,
            hash,
            signature,
            ..
        }) = self.read_state(n)
        else {
            bail!("record_download_response called on patch {n} not in Downloading");
        };
        self.write_state(
            n,
            &PatchState::Downloading {
                url,
                hash,
                signature,
                expected_size,
                validator: validator.map(String::from),
            },
        )
    }

    /// Transitions `n` from `Downloading` to `Downloaded` after the
    /// download completes. `size` is the actual on-disk size of the
    /// compressed bytes.
    pub fn record_download_complete(&self, n: usize, size: u64) -> Result<()> {
        let (url, hash, signature) = match self.read_state(n) {
            Some(PatchState::Downloading {
                url,
                hash,
                signature,
                ..
            }) => (url, hash, signature),
            // Idempotent: a second "complete" call on an already-Downloaded
            // patch is a no-op (e.g. process restarted just before this).
            Some(PatchState::Downloaded {
                url,
                hash,
                signature,
                ..
            }) => (url, hash, signature),
            other => {
                anyhow::bail!(
                    "record_download_complete called on patch {n} in unexpected state: {other:?}"
                );
            }
        };
        self.write_state(
            n,
            &PatchState::Downloaded {
                url,
                hash,
                signature,
                size,
            },
        )
    }

    /// Records that this process is starting to boot patch `n`. The
    /// breadcrumb in `pointers.currently_booting_patch` survives a process
    /// crash, which is how we detect boot-time crashes on the next init
    /// (see [`detect_boot_crash_on_init`]).
    ///
    /// Sanity-checks that `n` matches `next_boot_patch` — guards against
    /// the engine reporting that it's booting some patch other than the
    /// one we said to boot. Carries forward the same defensive check the
    /// prior `PatchManager::record_boot_start_for_patch` had.
    pub fn record_boot_start(&mut self, n: usize) -> Result<()> {
        match self.read_state(n) {
            Some(PatchState::Installed { .. }) => {}
            other => {
                bail!("record_boot_start({n}) expected Installed, got {other:?}");
            }
        }
        match self.pointers.next_boot_patch {
            Some(next) if next == n => {}
            Some(next) => bail!("record_boot_start({n}) but next_boot_patch is {next}"),
            None => bail!("record_boot_start({n}) but next_boot_patch is unset"),
        }
        self.set_breadcrumb(n)
    }

    fn set_breadcrumb(&mut self, n: usize) -> Result<()> {
        self.pointers.currently_booting_patch = Some(n);
        self.pointers.boot_started_at = Some(crate::time::unix_timestamp());
        self.save_pointers()
    }

    /// Clears the breadcrumb without promoting the patch: the engine has
    /// built its Shell but may never run Dart (an add-to-app engine created
    /// and never run), and a process that ends now didn't crash running the
    /// patch. [`Self::record_boot_resume`] arms it again when the engine
    /// launches the root isolate. Clears only a breadcrumb naming `n`, the
    /// patch this process loaded: one naming another patch is another
    /// process's boot.
    pub fn record_boot_pause(&mut self, n: usize) -> Result<()> {
        if self.pointers.currently_booting_patch != Some(n) {
            return Ok(());
        }
        self.pointers.currently_booting_patch = None;
        self.pointers.boot_started_at = None;
        self.save_pointers()
    }

    /// Arms the breadcrumb again for patch `n`, the patch this process
    /// loaded, when the engine launches the root isolate. Unlike
    /// [`Self::record_boot_start`] it doesn't require `n` to still be
    /// `next_boot_patch`: what matters is the patch that is running.
    pub fn record_boot_resume(&mut self, n: usize) -> Result<()> {
        match self.read_state(n) {
            Some(PatchState::Installed { .. }) => {}
            other => {
                bail!("record_boot_resume({n}) expected Installed, got {other:?}");
            }
        }
        self.set_breadcrumb(n)
    }

    /// Records a successful boot. Promotes `currently_booting_patch` to
    /// `last_booted_patch` and runs cleanup on older patches (per-patch
    /// state-aware: Bad tombstones survive, others are forgotten). Returns
    /// the patch recorded as booted.
    ///
    /// Records only a patch still `Installed`: a breadcrumb naming anything
    /// else (rolled back, marked Bad, or gone since the boot started) is
    /// cleared without promoting it, so `last_booted_patch` never names a
    /// patch that can't boot, and `Ok(None)` is returned.
    pub fn record_boot_success(&mut self) -> Result<Option<usize>> {
        let n = self
            .pointers
            .currently_booting_patch
            .context("record_boot_success without currently_booting_patch")?;
        let installed = matches!(self.read_state(n), Some(PatchState::Installed { .. }));
        if installed {
            self.pointers.last_booted_patch = Some(n);
        } else {
            shorebird_info!(
                "Patch {} booted but is no longer installed; not recording it",
                n
            );
        }
        self.pointers.currently_booting_patch = None;
        self.pointers.boot_started_at = None;
        self.save_pointers()?;
        if !installed {
            return Ok(None);
        }
        self.cleanup_older_than(n);
        Ok(Some(n))
    }

    /// Server-driven rollback of patch `n`: forgets it (a Bad tombstone
    /// survives), clears the boot breadcrumb if it names `n` (a death now is
    /// not a crash in a patch that's gone, and nothing should promote it),
    /// and recomputes `next_boot_patch`. This is the one path that removes
    /// the patch being booted.
    ///
    /// The breadcrumb is cleared before the files go, so a death between the
    /// two, or a delete that fails (a file held open on Windows), never
    /// leaves a rolled-back patch armed to be blamed or promoted.
    pub fn uninstall(&mut self, n: usize) -> Result<()> {
        self.uninstall_preserving_running_assets(n, None)
    }

    /// Server-driven rollback of patch `n` that defers removing `assets/` when
    /// `n` is the currently booted patch so lazy asset opens cannot split-brain
    /// mid-session. Clears `state.json`, `dlc.vmcode`, and pointers now; the
    /// orphaned patch directory is swept by [`Self::cleanup_unreferenced_patch_dirs`]
    /// on the next cold boot.
    pub fn uninstall_preserving_running_assets(
        &mut self,
        n: usize,
        running_patch: Option<usize>,
    ) -> Result<()> {
        if self.pointers.currently_booting_patch == Some(n) {
            self.pointers.currently_booting_patch = None;
            self.pointers.boot_started_at = None;
            self.save_pointers()?;
        }
        if running_patch == Some(n) && self.installed_assets_dir(n).exists() {
            let preserve_state = matches!(self.read_state(n), Some(PatchState::Bad { .. }));
            self.delete_patch_files(n, preserve_state, true)?;
        } else {
            self.cleanup(n)?;
        }
        self.recompute_next_boot()
    }

    /// Cold-boot sweep for orphaned patch directories left behind by
    /// [`Self::uninstall_preserving_running_assets`]. Removes numeric patch
    /// directories that have no `state.json` and are not referenced by any
    /// release pointer, leaving tombstones, in-flight downloads, and installed
    /// patches intact.
    pub fn cleanup_unreferenced_patch_dirs(&self) {
        let Ok(entries) = std::fs::read_dir(self.patches_root()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(num) = name.parse::<usize>() else {
                continue;
            };
            let referenced = Some(num) == self.pointers.next_boot_patch
                || Some(num) == self.pointers.last_booted_patch
                || Some(num) == self.pointers.currently_booting_patch;
            if referenced || self.state_path(num).exists() {
                continue;
            }
            if let Err(e) = self.forget_dir(num) {
                shorebird_error!("cleanup_unreferenced_patch_dirs({}) failed: {:?}", num, e);
            }
        }
    }

    /// Launch sweep for the directories of install attempts that were killed
    /// (see [`create_install_dir`]). A directory younger than
    /// [`STALE_INSTALL_AGE`] may belong to an install still running in
    /// another process of the app, so it is left for a later launch.
    pub fn cleanup_stale_install_dirs(&self) {
        let Ok(entries) = std::fs::read_dir(&self.state_root) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(INSTALL_DIR_PREFIX)
            {
                continue;
            }
            // A time in the future (the clock moved back) counts as young.
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age >= STALE_INSTALL_AGE));
            if stale {
                if let Err(e) = std::fs::remove_dir_all(entry.path()) {
                    shorebird_error!("Failed to remove {:?}: {:?}", entry.path(), e);
                }
            }
        }
    }

    /// Moves an install of patch `n` staged in `install_dir` (see
    /// [`create_install_dir`]) into `patches/{N}/`: the artifact if
    /// `has_code`, the assets if `has_assets`, each by one rename, so no
    /// reader ever sees either half written. Call with the state lock held,
    /// before recording the install: until then nothing reads these paths.
    ///
    /// What is already there was left by an install that died before
    /// recording itself, and is replaced. A rename replaces a file, but not
    /// a directory (never on Windows, only an empty one elsewhere), so old
    /// assets are first moved into `install_dir`, to be removed with it.
    pub fn place_install(
        &self,
        n: usize,
        install_dir: &Path,
        has_code: bool,
        has_assets: bool,
    ) -> Result<()> {
        // Staging writes the manifest first. If it's gone, launch cleanup
        // removed this install's directory mid-staging, and what's there now
        // is only the assets staged since.
        if has_assets && !asset_manifest::manifest_path(&staged_assets_dir(install_dir)).is_file() {
            bail!("Staged assets of patch {n} have no manifest; not installing them.");
        }
        let dir = self.patch_dir(n);
        std::fs::create_dir_all(&dir).with_file_context(FileOperation::CreateDir, &dir)?;
        if has_code {
            let dest = self.installed_artifact_path(n);
            std::fs::rename(staged_artifact_path(install_dir), &dest)
                .with_file_context(FileOperation::RenameFile, &dest)?;
        }
        if has_assets {
            let dest = self.installed_assets_dir(n);
            match std::fs::rename(&dest, install_dir.join("replaced-assets")) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).with_file_context(FileOperation::RenameFile, &dest);
                }
                _ => {}
            }
            std::fs::rename(staged_assets_dir(install_dir), &dest)
                .with_file_context(FileOperation::RenameFile, &dest)?;
        }
        Ok(())
    }

    /// Records that patch `n` failed to boot. Marks the patch
    /// `Bad{BootCrash}`, clears the boot breadcrumb, and recomputes
    /// `next_boot_patch`.
    ///
    /// The patch number is passed in (rather than read from
    /// `currently_booting_patch`) to match the prior PatchManager API
    /// shape — most call sites already have the number in hand. The
    /// breadcrumb is cleared regardless of whether it matched.
    ///
    /// `mark_bad` runs *before* clearing the breadcrumb so a crash
    /// between the two leaves a still-set `currently_booting_patch`
    /// pointing at an already-Bad patch. Next init's
    /// `detect_boot_crash_on_init` re-runs this path; `mark_bad` is
    /// idempotent on Bad → Bad. Reverse the order and a crash strands
    /// an `Installed` patch with no breadcrumb — the next boot retries
    /// it silently.
    pub fn record_boot_failure(&mut self, n: usize) -> Result<()> {
        self.mark_bad(n, BadReason::BootCrash)?;
        self.pointers.currently_booting_patch = None;
        self.pointers.boot_started_at = None;
        self.save_pointers()?;
        self.recompute_next_boot()
    }

    /// Called at init. If `currently_booting_patch` is still set from a
    /// prior process, that boot crashed without recording success or
    /// failure — transition the patch to `Bad{BootCrash}` and recompute
    /// `next_boot_patch`. Returns the patch number that was recovered,
    /// if any.
    pub fn detect_boot_crash_on_init(&mut self) -> Result<Option<usize>> {
        let Some(n) = self.pointers.currently_booting_patch else {
            return Ok(None);
        };
        self.record_boot_failure(n)?;
        Ok(Some(n))
    }

    /// Validates that `next_boot_patch` is bootable (its on-disk size
    /// matches `Installed.size`, and in `Strict` mode its signature
    /// verifies against `public_key`). On failure, marks the patch
    /// `Bad{ValidationFailed}` and recomputes `next_boot_patch`.
    pub fn validate_next_boot_patch(
        &mut self,
        public_key: Option<&str>,
        mode: PatchVerificationMode,
    ) -> Result<()> {
        let Some(n) = self.pointers.next_boot_patch else {
            return Ok(());
        };
        if let Err(e) = self.validate_installed_patch(n, public_key, mode) {
            shorebird_error!("Patch {} failed validation: {:?}", n, e);
            self.mark_bad(n, BadReason::ValidationFailed)?;
            self.recompute_next_boot()?;
            return Err(e);
        }
        Ok(())
    }

    /// Ensures `next_boot_patch` points at a usable Installed patch.
    /// If it already does, no-op. Otherwise (None, Bad, or Unknown) it
    /// falls back to `last_booted_patch` if that patch is currently
    /// Installed; otherwise None (boot the base release).
    ///
    /// Crucially, this does not stomp a valid `next_boot_patch` —
    /// otherwise a check that processes server rollbacks would clobber
    /// a freshly installed newer patch by promoting the older
    /// `last_booted_patch` back into `next_boot_patch`.
    ///
    /// Also clears `last_booted_patch` if its on-disk record is gone
    /// (Unknown), so `pointers.json` doesn't accumulate references to
    /// nothing. A `last_booted_patch` whose state is `Bad` is left
    /// alone — that's a useful historical breadcrumb and recompute
    /// will simply not promote it.
    ///
    /// We deliberately don't scan `patches/` for arbitrary Installed
    /// patches — within a release there are at most a couple of patches
    /// active at once, and the last successfully booted patch is the
    /// only one we have evidence works on this device.
    ///
    /// Concretely: this is a fall-back-to-`last_booted_patch`-only
    /// policy, not a fall-back-to-anything-bootable scan. If
    /// `last_booted_patch` is `None` (e.g. fresh install of a release
    /// where the freshly Installed `next_boot_patch` then fails
    /// validation), we go to base release even when an older Installed
    /// patch may be sitting in `patches/`.
    pub fn recompute_next_boot(&mut self) -> Result<()> {
        let mut dirty = false;
        if let Some(lb) = self.pointers.last_booted_patch {
            if self.read_state(lb).is_none() {
                self.pointers.last_booted_patch = None;
                dirty = true;
            }
        }
        let already_valid = self
            .pointers
            .next_boot_patch
            .is_some_and(|n| matches!(self.read_state(n), Some(PatchState::Installed { .. })));
        if !already_valid {
            let new_target = self
                .pointers
                .last_booted_patch
                .filter(|&lb| matches!(self.read_state(lb), Some(PatchState::Installed { .. })));
            if self.pointers.next_boot_patch != new_target {
                self.pointers.next_boot_patch = new_target;
                dirty = true;
            }
        }
        if dirty {
            self.save_pointers()?;
        }
        Ok(())
    }

    /// Sets `next_boot_patch` to a freshly Installed patch. Replaces any
    /// prior `next_boot_patch` that was Installed-but-never-booted (those
    /// are forgotten via [`cleanup`]); a Bad tombstone in that slot is
    /// preserved.
    ///
    /// Never retires a patch in use: the last booted patch (the fallback),
    /// the patch named in `currently_booting_patch` (a boot in progress, in
    /// this process or another), or `running_patch`, the patch this process
    /// loaded (its breadcrumb is cleared while an engine is built and not
    /// yet run). Such a patch stays `Installed` until a later boot's
    /// [`Self::record_boot_success`] cleans up older patches.
    pub fn promote_to_next_boot(&mut self, n: usize, running_patch: Option<usize>) -> Result<()> {
        if !matches!(self.read_state(n), Some(PatchState::Installed { .. })) {
            bail!("promote_to_next_boot({n}) requires Installed state");
        }
        if let Some(prev) = self.pointers.next_boot_patch {
            let in_use = Some(prev) == self.pointers.last_booted_patch
                || Some(prev) == self.pointers.currently_booting_patch
                || Some(prev) == running_patch;
            if prev != n && !in_use {
                self.cleanup(prev)?;
            }
        }
        self.pointers.next_boot_patch = Some(n);
        self.save_pointers()
    }

    /// Validates a specific Installed patch against its on-disk artifacts.
    fn validate_installed_patch(
        &self,
        n: usize,
        public_key: Option<&str>,
        mode: PatchVerificationMode,
    ) -> Result<()> {
        let (expected_size, signature, has_code_artifact) = match self.read_state(n) {
            Some(PatchState::Installed {
                size,
                signature,
                has_code_artifact,
            }) => (size, signature, has_code_artifact),
            other => bail!("Patch {n} is not Installed: {other:?}"),
        };
        if !has_code_artifact {
            return self.validate_installed_assets(n, false);
        }
        let path = self.installed_artifact_path(n);
        if !path.exists() {
            bail!("Patch {n} artifact missing at {}", path.display());
        }
        let actual_size = std::fs::metadata(&path)?.len();
        if actual_size != expected_size {
            bail!(
                "Patch {n} size {} on disk, expected {}",
                actual_size,
                expected_size
            );
        }
        if mode == PatchVerificationMode::Strict {
            if let Some(public_key) = public_key {
                let actual_hash = signing::hash_file(&path)?;
                signing::check_patch_signature(
                    &actual_hash,
                    signature.as_deref(),
                    Some(public_key),
                )
                .context(crate::updater::UpdateError::InvalidSignature)?;
            } else {
                shorebird_info!("No public key configured; skipping signature verification");
            }
        }
        self.validate_installed_assets(n, true)
    }

    /// Size-only boot validation for patched assets: parses `assets/manifest.json`
    /// and checks every listed file's on-disk byte length without SHA-256 reads.
    fn validate_installed_assets(&self, n: usize, has_code_artifact: bool) -> Result<()> {
        let assets_dir = self.installed_assets_dir(n);
        if !assets_dir.exists() {
            if !has_code_artifact {
                bail!("Patch {n} has no code artifact and no assets directory");
            }
            return Ok(());
        }
        let manifest_file = asset_manifest::manifest_path(&assets_dir);
        let bytes = std::fs::read(&manifest_file).with_context(|| {
            format!(
                "Patch {n} asset manifest missing at {}",
                manifest_file.display()
            )
        })?;
        let manifest = asset_manifest::PatchAssetManifest::parse(&bytes)?;
        if !has_code_artifact && manifest.assets.is_empty() {
            bail!("Patch {n} has no code artifact and no patched assets");
        }
        let files_root = asset_manifest::asset_files_path(&assets_dir);
        for (key, entry) in &manifest.assets {
            let asset_path = asset_manifest::asset_path_for_key(&files_root, key)?;
            let meta = std::fs::metadata(&asset_path)
                .with_context(|| format!("Patch {n} asset missing at {}", asset_path.display()))?;
            if !meta.is_file() {
                bail!("Patch {n} asset at {} is not a file", asset_path.display());
            }
            if meta.len() != entry.size {
                bail!(
                    "Patch {n} asset {key:?} size {} on disk, expected {}",
                    meta.len(),
                    entry.size
                );
            }
        }
        Ok(())
    }

    /// Walks `state_root/patches/` and runs [`cleanup`] on every patch
    /// with number < `n`, except `next_boot_patch`. State-aware per-patch: Bad tombstones
    /// survive, everything else is forgotten. Anything in `patches/`
    /// whose name doesn't parse as a patch number is unrecognized
    /// garbage (we own the directory) and gets removed wholesale.
    ///
    /// Then sweeps `download_root/` via [`cleanup_orphan_downloads`]:
    /// every file in there should correspond to a patch in
    /// `Downloading` or `Downloaded` state; anything else is orphan
    /// or stale and gets removed. We own `download_root/` and don't
    /// rely on OS cache eviction to clean up after us.
    ///
    /// Best-effort — errors are logged so a single bad entry can't
    /// block the cleanup of others.
    fn cleanup_older_than(&self, n: usize) {
        // A lower patch made next boot while `n` was booting (a device that
        // switched to a track whose latest patch is lower) is kept: it is
        // what the app asked to boot next.
        let next_boot = self.pointers.next_boot_patch;
        if let Ok(entries) = std::fs::read_dir(self.patches_root()) {
            for entry in entries.flatten() {
                let path = entry.path();
                let name_string = entry.file_name().to_string_lossy().into_owned();
                match name_string.parse::<usize>() {
                    Ok(num) if num < n && Some(num) != next_boot => {
                        if let Err(e) = self.cleanup(num) {
                            shorebird_error!("cleanup({}) failed: {:?}", num, e);
                        }
                    }
                    Ok(_) => {} // current or newer; leave alone.
                    Err(_) => {
                        // Anything in patches/ whose name isn't a patch
                        // number is corruption / leftover from prior
                        // versions / debug residue and is safe to remove.
                        let result = if path.is_dir() {
                            std::fs::remove_dir_all(&path)
                        } else {
                            std::fs::remove_file(&path)
                        };
                        if let Err(e) = result {
                            shorebird_error!(
                                "Failed to remove unrecognized entry {:?}: {:?}",
                                path,
                                e
                            );
                        }
                    }
                }
            }
        }
        self.cleanup_orphan_downloads();
    }

    /// Sweeps `download_root/` for files that don't correspond to a
    /// live download. A download file is "live" only when its patch
    /// is in `Downloading` or `Downloaded` state — any other
    /// situation (no state.json, state is `Installed` or `Bad`, name
    /// isn't a patch number) is an orphan we should clean up. The
    /// `Installed` and `Bad` cases shouldn't happen in normal flow
    /// (`record_install_complete` and `mark_bad` already remove the
    /// download), but the safety net costs nothing.
    fn cleanup_orphan_downloads(&self) {
        let Ok(entries) = std::fs::read_dir(&self.download_root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let keep = match name.parse::<usize>() {
                Ok(num) => matches!(
                    self.read_state(num),
                    Some(PatchState::Downloading { .. } | PatchState::Downloaded { .. })
                ),
                Err(_) => false,
            };
            if keep {
                continue;
            }
            let result = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(e) = result {
                shorebird_error!("Failed to remove orphan download {:?}: {:?}", path, e);
            }
        }
    }

    /// Transitions `n` from `Downloaded` to `Installed`. `installed_size`
    /// is the on-disk size of the inflated artifact (what
    /// `validate_installed_patch` will check against on next boot).
    /// Also removes the now-unneeded compressed `download` file.
    pub fn record_install_complete(&self, n: usize, installed_size: u64) -> Result<()> {
        let signature = match self.read_state(n) {
            Some(PatchState::Downloaded { signature, .. }) => signature,
            other => {
                anyhow::bail!(
                    "record_install_complete called on patch {n} in unexpected state: {other:?}"
                );
            }
        };
        self.write_state(
            n,
            &PatchState::Installed {
                signature,
                size: installed_size,
                has_code_artifact: true,
            },
        )?;
        // The compressed bytes in the cache dir are no longer needed;
        // the dlc.vmcode is the canonical artifact going forward.
        let download = self.download_artifact_path(n);
        if download.exists() {
            if let Err(e) = std::fs::remove_file(&download) {
                shorebird_error!("Failed to remove download file for patch {}: {:?}", n, e);
            }
            crate::crash_point::crash_point("installed patch's download removed");
        }
        Ok(())
    }

    /// Transitions a code-optional (asset-only) patch `n` directly to `Installed`.
    pub fn record_asset_only_install_complete(&self, n: usize) -> Result<()> {
        self.write_state(
            n,
            &PatchState::Installed {
                signature: None,
                size: 0,
                has_code_artifact: false,
            },
        )?;
        let _ = std::fs::remove_file(self.download_artifact_path(n));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, PatchLifecycle) {
        let tmp = TempDir::new().unwrap();
        let state_root = tmp.path().to_path_buf();
        let download_root = tmp.path().join("downloads");
        let lifecycle = PatchLifecycle::load_or_default(state_root, download_root);
        (tmp, lifecycle)
    }

    /// Two-process lifecycle helper: rebuilds a `PatchLifecycle`
    /// against the same on-disk roots a prior `fixture()` set up.
    fn reload_at(tmp_path: &Path) -> PatchLifecycle {
        PatchLifecycle::load_or_default(tmp_path.to_path_buf(), tmp_path.join("downloads"))
    }

    #[test]
    fn read_state_returns_none_when_patch_unknown() {
        let (_tmp, lifecycle) = fixture();
        assert!(lifecycle.read_state(1).is_none());
    }

    #[test]
    fn write_then_read_roundtrips() {
        let (_tmp, lifecycle) = fixture();
        let state = PatchState::Downloaded {
            url: "https://example.com/p1".into(),
            hash: "abc".into(),
            signature: Some("sig".into()),
            size: 1234,
        };
        lifecycle.write_state(1, &state).unwrap();
        assert_eq!(lifecycle.read_state(1), Some(state));
    }

    #[test]
    fn read_state_is_none_for_corrupt_state_json() {
        let (_tmp, lifecycle) = fixture();
        let path = lifecycle.state_path(1);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        // Corrupt JSON returns None — caller treats as Unknown and starts fresh.
        assert!(lifecycle.read_state(1).is_none());
    }

    #[test]
    fn mark_bad_preserves_metadata_from_installed() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Installed {
                    signature: Some("s".into()),
                    size: 999,
                    has_code_artifact: true,
                },
            )
            .unwrap();
        lifecycle.mark_bad(1, BadReason::BootCrash).unwrap();
        match lifecycle.read_state(1).unwrap() {
            PatchState::Bad {
                reason,
                hash,
                signature,
                size,
            } => {
                assert_eq!(reason, BadReason::BootCrash);
                // Installed has no hash field; Bad.hash is None for
                // Installed→Bad transitions.
                assert_eq!(hash, None);
                assert_eq!(signature, Some("s".into()));
                assert_eq!(size, Some(999));
            }
            other => panic!("expected Bad, got {other:?}"),
        }
    }

    #[test]
    fn mark_bad_on_unknown_patch_records_no_metadata() {
        let (_tmp, lifecycle) = fixture();
        lifecycle.mark_bad(1, BadReason::ValidationFailed).unwrap();
        match lifecycle.read_state(1).unwrap() {
            PatchState::Bad {
                reason,
                hash,
                signature,
                size,
            } => {
                assert_eq!(reason, BadReason::ValidationFailed);
                assert!(hash.is_none());
                assert!(signature.is_none());
                assert!(size.is_none());
            }
            other => panic!("expected Bad, got {other:?}"),
        }
    }

    #[test]
    fn mark_bad_from_downloading_records_partial_file_size() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloading {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: Some("s".into()),
                    expected_size: None,
                    validator: None,
                },
            )
            .unwrap();
        // File size on disk is what gets recorded as the patch's "size"
        // — there's no recorded count in Downloading anymore.
        let path = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; 250]).unwrap();

        lifecycle.mark_bad(1, BadReason::InvalidPatchBytes).unwrap();

        match lifecycle.read_state(1).unwrap() {
            PatchState::Bad {
                reason,
                hash,
                signature,
                size,
            } => {
                assert_eq!(reason, BadReason::InvalidPatchBytes);
                assert_eq!(hash, Some("h".into()));
                assert_eq!(signature, Some("s".into()));
                assert_eq!(size, Some(250));
            }
            other => panic!("expected Bad, got {other:?}"),
        }
    }

    #[test]
    fn mark_bad_overwrites_reason_when_already_bad() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Bad {
                    reason: BadReason::BootCrash,
                    hash: Some("h".into()),
                    signature: Some("s".into()),
                    size: Some(99),
                },
            )
            .unwrap();
        lifecycle.mark_bad(1, BadReason::ValidationFailed).unwrap();
        // Reason changed, other fields preserved.
        match lifecycle.read_state(1).unwrap() {
            PatchState::Bad {
                reason,
                hash,
                signature,
                size,
            } => {
                assert_eq!(reason, BadReason::ValidationFailed);
                assert_eq!(hash, Some("h".into()));
                assert_eq!(signature, Some("s".into()));
                assert_eq!(size, Some(99));
            }
            other => panic!("expected Bad, got {other:?}"),
        }
    }

    #[test]
    // Ports the artifact-deletion half of
    // `patch_manager.rs::record_boot_failure_for_patch_tests::deletes_failed_patch_artifacts`.
    // The state-machine equivalent is "mark_bad records the tombstone
    // and deletes the artifact"; tested separately from the
    // `record_boot_failure` flow because the same path is used by
    // multiple Bad transitions (BootCrash, ValidationFailed, etc.).
    fn mark_bad_deletes_artifact_files_but_keeps_tombstone() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloaded {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: None,
                    size: 100,
                },
            )
            .unwrap();
        // Drop fake artifact files alongside state.json.
        let dir = lifecycle.patch_dir(1);
        std::fs::write(dir.join("download"), b"compressed bytes").unwrap();
        std::fs::write(dir.join("dlc.vmcode"), b"installed bytes").unwrap();

        lifecycle.mark_bad(1, BadReason::InvalidPatchBytes).unwrap();

        assert!(lifecycle.state_path(1).exists(), "tombstone preserved");
        assert!(!dir.join("download").exists(), "artifact gone");
        assert!(!dir.join("dlc.vmcode").exists(), "artifact gone");
    }

    #[test]
    fn cleanup_on_bad_patch_keeps_tombstone() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Bad {
                    reason: BadReason::BootCrash,
                    hash: Some("h".into()),
                    signature: None,
                    size: Some(50),
                },
            )
            .unwrap();
        // Stale artifact bytes left around (e.g. from a crash between
        // mark_bad's state write and its cleanup) should be swept up.
        let dir = lifecycle.patch_dir(1);
        std::fs::write(dir.join("download"), b"stale").unwrap();

        lifecycle.cleanup(1).unwrap();

        assert!(lifecycle.state_path(1).exists());
        assert!(!dir.join("download").exists());
    }

    #[test]
    fn cleanup_on_non_bad_patch_forgets_entirely() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Installed {
                    signature: None,
                    size: 100,
                    has_code_artifact: true,
                },
            )
            .unwrap();
        std::fs::write(lifecycle.patch_dir(1).join("dlc.vmcode"), b"x").unwrap();

        lifecycle.cleanup(1).unwrap();

        assert!(!lifecycle.patch_dir(1).exists());
        assert!(lifecycle.read_state(1).is_none());
    }

    #[test]
    fn cleanup_on_unknown_patch_is_noop() {
        let (_tmp, lifecycle) = fixture();
        lifecycle.cleanup(99).unwrap(); // Should not error.
    }

    #[test]
    fn cleanup_is_idempotent() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Installed {
                    signature: None,
                    size: 1,
                    has_code_artifact: true,
                },
            )
            .unwrap();
        lifecycle.cleanup(1).unwrap();
        lifecycle.cleanup(1).unwrap(); // No-op the second time.
    }

    #[test]
    fn pointers_load_default_when_missing() {
        let (_tmp, lifecycle) = fixture();
        assert_eq!(lifecycle.pointers(), &ReleasePointers::default());
    }

    #[test]
    fn pointers_save_and_reload_roundtrip() {
        let tmp = TempDir::new().unwrap();
        {
            let mut lifecycle = reload_at(tmp.path());
            lifecycle.pointers = ReleasePointers {
                next_boot_patch: Some(3),
                last_booted_patch: Some(2),
                currently_booting_patch: None,
                boot_started_at: None,
            };
            lifecycle.save_pointers().unwrap();
        }
        let reloaded = reload_at(tmp.path());
        assert_eq!(reloaded.pointers().next_boot_patch, Some(3));
        assert_eq!(reloaded.pointers().last_booted_patch, Some(2));
    }

    #[test]
    fn pointers_load_default_on_corrupt_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(POINTERS_FILE), "not json").unwrap();
        let lifecycle = reload_at(tmp.path());
        assert_eq!(lifecycle.pointers(), &ReleasePointers::default());
    }

    #[test]
    fn artifact_path_helpers_live_in_their_respective_roots() {
        // The installed artifact lives under state_root/patches/{N}/.
        // The compressed download lives under download_root/{N} (flat).
        // They're in DIFFERENT roots so the OS can evict downloads
        // independently of installed patches.
        let (_tmp, lifecycle) = fixture();
        let download = lifecycle.download_artifact_path(7);
        let installed = lifecycle.installed_artifact_path(7);
        assert_eq!(installed.parent().unwrap(), lifecycle.patch_dir(7));
        // Download path is `{download_root}/{N}` — its parent is the
        // download root, distinct from patch_dir.
        assert_ne!(download.parent().unwrap(), lifecycle.patch_dir(7));
        assert_eq!(download.file_name().unwrap(), "7");
    }

    #[test]
    fn decide_start_unknown_patch_is_fresh() {
        let (_tmp, lifecycle) = fixture();
        assert_eq!(
            lifecycle.decide_start(1, "https://example/p", "h", None),
            DownloadAction::Fresh
        );
    }

    #[test]
    fn decide_start_resumes_matching_downloading() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloading {
                    url: "https://example/p".into(),
                    hash: "h".into(),
                    signature: None,
                    expected_size: None,
                    validator: None,
                },
            )
            .unwrap();
        let dl = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(dl.parent().unwrap()).unwrap();
        std::fs::write(&dl, vec![0u8; 250]).unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "https://example/p", "h", None),
            DownloadAction::Resume {
                offset: 250,
                validator: None
            }
        );
    }

    fn downloading(expected_size: Option<u64>, validator: Option<&str>) -> PatchState {
        PatchState::Downloading {
            url: "https://example/p".into(),
            hash: "h".into(),
            signature: None,
            expected_size,
            validator: validator.map(String::from),
        }
    }

    fn write_download(lifecycle: &PatchLifecycle, len: usize) {
        let dl = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(dl.parent().unwrap()).unwrap();
        std::fs::write(&dl, vec![0u8; len]).unwrap();
    }

    #[test]
    fn decide_start_downloading_by_size_on_disk() {
        // (recorded size, bytes on disk) -> action
        let cases = [
            (Some(250), 250, DownloadAction::Complete),
            // Longer than the object: the server answers 416 (rule 4).
            (
                Some(250),
                300,
                DownloadAction::Resume {
                    offset: 300,
                    validator: Some("\"e\"".into()),
                },
            ),
            (Some(250), 0, DownloadAction::Fresh),
            (
                Some(250),
                100,
                DownloadAction::Resume {
                    offset: 100,
                    validator: Some("\"e\"".into()),
                },
            ),
            (
                None,
                250,
                DownloadAction::Resume {
                    offset: 250,
                    validator: Some("\"e\"".into()),
                },
            ),
        ];
        for (expected_size, on_disk, action) in cases {
            let (_tmp, lifecycle) = fixture();
            lifecycle
                .write_state(1, &downloading(expected_size, Some("\"e\"")))
                .unwrap();
            write_download(&lifecycle, on_disk);
            assert_eq!(
                lifecycle.decide_start(1, "https://example/p", "h", None),
                action,
                "{expected_size:?} {on_disk}"
            );
        }
    }

    #[test]
    fn record_download_response_keeps_the_offer() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .record_download_started(1, "https://example/p", "h", None)
            .unwrap();
        lifecycle
            .record_download_response(1, Some(250), Some("\"e\""))
            .unwrap();
        assert_eq!(
            lifecycle.read_state(1),
            Some(downloading(Some(250), Some("\"e\"")))
        );
    }

    #[test]
    fn downloading_state_without_new_fields_still_reads() {
        let (_tmp, lifecycle) = fixture();
        let path = lifecycle.state_path(1);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"kind":"Downloading","url":"https://example/p","hash":"h","signature":null}"#,
        )
        .unwrap();
        assert_eq!(lifecycle.read_state(1), Some(downloading(None, None)));
    }

    // Way in #5: two processes. A has every byte on disk and is about to
    // record `Downloaded` when B checks. Before, B resumed past the end (or
    // overwrote A's `Downloaded` with `Downloading`), leaving a whole file
    // that sent 416 forever. Now B sees the download is complete, and any
    // interleaving of A's and B's writes leaves a state that completes.
    #[test]
    fn second_process_sees_a_whole_download_as_complete() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .record_download_started(1, "https://example/p", "h", None)
            .unwrap();
        lifecycle
            .record_download_response(1, Some(250), None)
            .unwrap();
        write_download(&lifecycle, 250);
        // B decides while A hasn't recorded completion yet.
        assert_eq!(
            lifecycle.decide_start(1, "https://example/p", "h", None),
            DownloadAction::Complete
        );
        // A records `Downloaded`, then a slow B (an older decision) writes
        // its response record over it: it refuses, as the state moved on.
        lifecycle.record_download_complete(1, 250).unwrap();
        assert!(lifecycle
            .record_download_response(1, Some(250), None)
            .is_err());
        assert_eq!(
            lifecycle.decide_start(1, "https://example/p", "h", None),
            DownloadAction::Complete
        );
    }

    #[test]
    fn decide_start_downloading_with_missing_file_starts_fresh() {
        let (_tmp, lifecycle) = fixture();
        // State says we were 250 bytes in, but the file is gone (e.g.
        // OS evicted it from the code cache).
        lifecycle
            .write_state(
                1,
                &PatchState::Downloading {
                    url: "https://example/p".into(),
                    hash: "h".into(),
                    signature: None,
                    expected_size: None,
                    validator: None,
                },
            )
            .unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "https://example/p", "h", None),
            DownloadAction::Fresh
        );
    }

    #[test]
    fn decide_start_url_mismatch_starts_fresh() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloading {
                    url: "https://old.example/p".into(),
                    hash: "h".into(),
                    signature: None,
                    expected_size: None,
                    validator: None,
                },
            )
            .unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "https://new.example/p", "h", None),
            DownloadAction::Fresh
        );
    }

    #[test]
    fn decide_start_hash_mismatch_starts_fresh() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloaded {
                    url: "u".into(),
                    hash: "old".into(),
                    signature: None,
                    size: 1000,
                },
            )
            .unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "u", "new", None),
            DownloadAction::Fresh
        );
    }

    #[test]
    fn decide_start_complete_skips_fetch() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloaded {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: None,
                    size: 1000,
                },
            )
            .unwrap();
        let dl = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(dl.parent().unwrap()).unwrap();
        std::fs::write(&dl, vec![0u8; 1000]).unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", None),
            DownloadAction::Complete
        );
    }

    #[test]
    fn decide_start_signature_change_starts_fresh() {
        // The verified signature must be the one carried into `Installed`,
        // so bytes recorded under another signature are not reused.
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloaded {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: Some("old".into()),
                    size: 1000,
                },
            )
            .unwrap();
        let dl = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(dl.parent().unwrap()).unwrap();
        std::fs::write(&dl, vec![0u8; 1000]).unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", Some("new")),
            DownloadAction::Fresh
        );
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", Some("old")),
            DownloadAction::Complete
        );
    }

    #[test]
    fn signature_refusal_skips_only_the_refused_pair() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .record_download_started(1, "u", "h", Some("good"))
            .unwrap();
        let dl = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(dl.parent().unwrap()).unwrap();
        std::fs::write(&dl, b"partial").unwrap();

        lifecycle
            .record_signature_refused(1, "h", Some("bad"))
            .unwrap();
        assert!(!dl.exists(), "refusal removes the earlier download");
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", Some("bad")),
            DownloadAction::Skip(SkipReason::KnownBad)
        );
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", Some("good")),
            DownloadAction::Fresh
        );
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", None),
            DownloadAction::Fresh
        );
        assert_eq!(
            lifecycle.decide_start(1, "u", "other", Some("bad")),
            DownloadAction::Fresh
        );
    }

    #[test]
    fn decide_start_downloaded_with_missing_file_starts_fresh() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloaded {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: None,
                    size: 1000,
                },
            )
            .unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", None),
            DownloadAction::Fresh
        );
    }

    #[test]
    fn decide_start_downloaded_with_truncated_file_starts_fresh() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloaded {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: None,
                    size: 1000,
                },
            )
            .unwrap();
        let dl = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(dl.parent().unwrap()).unwrap();
        std::fs::write(&dl, vec![0u8; 400]).unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", None),
            DownloadAction::Fresh
        );
    }

    #[test]
    fn decide_start_skips_installed_next_boot_patch() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 1000);
        lifecycle.promote_to_next_boot(1, None).unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", None),
            DownloadAction::Skip(SkipReason::AlreadyInstalled)
        );
    }

    #[test]
    fn decide_start_reselects_installed_patch_that_is_not_next_boot() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 1000);
        install_state(&lifecycle, 2, 1000);
        lifecycle.promote_to_next_boot(1, None).unwrap();
        assert_eq!(
            lifecycle.decide_start(2, "u", "h", None),
            DownloadAction::Reselect
        );
        // With no next-boot patch at all, an installed patch is reselected too.
        lifecycle.pointers.next_boot_patch = None;
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", None),
            DownloadAction::Reselect
        );
    }

    #[test]
    fn decide_start_skips_bad() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Bad {
                    reason: BadReason::BootCrash,
                    hash: None,
                    signature: None,
                    size: None,
                },
            )
            .unwrap();
        assert_eq!(
            lifecycle.decide_start(1, "u", "h", None),
            DownloadAction::Skip(SkipReason::KnownBad)
        );
    }

    #[test]
    fn record_download_started_writes_downloading_state() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .record_download_started(1, "u", "h", Some("s"))
            .unwrap();
        assert_eq!(
            lifecycle.read_state(1).unwrap(),
            PatchState::Downloading {
                url: "u".into(),
                hash: "h".into(),
                signature: Some("s".into()),
                expected_size: None,
                validator: None,
            }
        );
    }

    #[test]
    fn record_download_complete_transitions_downloading_to_downloaded() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .record_download_started(1, "u", "h", None)
            .unwrap();
        lifecycle.record_download_complete(1, 1234).unwrap();
        assert_eq!(
            lifecycle.read_state(1).unwrap(),
            PatchState::Downloaded {
                url: "u".into(),
                hash: "h".into(),
                signature: None,
                size: 1234,
            }
        );
    }

    #[test]
    fn record_download_complete_is_idempotent_on_downloaded() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloaded {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: None,
                    size: 1234,
                },
            )
            .unwrap();
        // Second call doesn't error; size update reflects new value (e.g.
        // a server that retried with a different chunked-encoding total).
        lifecycle.record_download_complete(1, 5678).unwrap();
        match lifecycle.read_state(1).unwrap() {
            PatchState::Downloaded { size, .. } => assert_eq!(size, 5678),
            _ => panic!("expected Downloaded"),
        }
    }

    #[test]
    fn record_download_complete_errors_on_invalid_state() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Installed {
                    signature: None,
                    size: 100,
                    has_code_artifact: true,
                },
            )
            .unwrap();
        assert!(lifecycle.record_download_complete(1, 1234).is_err());
    }

    #[test]
    fn record_install_complete_transitions_to_installed_and_removes_download() {
        let (_tmp, lifecycle) = fixture();
        lifecycle
            .write_state(
                1,
                &PatchState::Downloaded {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: Some("s".into()),
                    size: 1234,
                },
            )
            .unwrap();
        let download_path = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(download_path.parent().unwrap()).unwrap();
        std::fs::write(&download_path, b"compressed").unwrap();

        lifecycle.record_install_complete(1, 9999).unwrap();

        assert_eq!(
            lifecycle.read_state(1).unwrap(),
            PatchState::Installed {
                signature: Some("s".into()),
                size: 9999,
                has_code_artifact: true,
            }
        );
        assert!(
            !download_path.exists(),
            "download file should be removed after install"
        );
    }

    #[test]
    fn record_install_complete_errors_on_invalid_state() {
        let (_tmp, lifecycle) = fixture();
        // No prior state: not Downloaded.
        assert!(lifecycle.record_install_complete(1, 1234).is_err());
    }

    /// Test helper: writes `Installed` state and the artifact file for
    /// patch `n` with the given size. Does *not* touch pointers —
    /// tests that exercise pointer management set them explicitly.
    fn install_state(lifecycle: &PatchLifecycle, n: usize, size: u64) {
        let path = lifecycle.installed_artifact_path(n);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; size as usize]).unwrap();
        lifecycle
            .write_state(
                n,
                &PatchState::Installed {
                    signature: None,
                    size,
                    has_code_artifact: true,
                },
            )
            .unwrap();
    }

    #[test]
    fn record_boot_start_requires_installed() {
        let (_tmp, mut lifecycle) = fixture();
        assert!(lifecycle.record_boot_start(1).is_err());

        install_state(&lifecycle, 1, 100);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        lifecycle.record_boot_start(1).unwrap();
        assert_eq!(lifecycle.pointers().currently_booting_patch, Some(1));
        assert!(lifecycle.pointers().boot_started_at.is_some());
    }

    #[test]
    fn record_boot_start_errs_when_no_next_boot_patch() {
        // Ports `patch_manager.rs::record_boot_success_for_patch_tests::errs_if_no_next_boot_patch`.
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        // pointers.next_boot_patch is unset; engine claiming to boot
        // patch 1 is a sanity violation.
        assert!(lifecycle.record_boot_start(1).is_err());
    }

    #[test]
    fn record_boot_start_errs_on_patch_number_mismatch() {
        // Ports `patch_manager.rs::record_boot_success_for_patch_tests::errs_if_patch_number_does_not_match_next_patch`.
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.pointers.next_boot_patch = Some(2);
        lifecycle.save_pointers().unwrap();
        // Engine claims to boot 1 but our pointer says 2.
        assert!(lifecycle.record_boot_start(1).is_err());
    }

    #[test]
    fn record_boot_pause_clears_breadcrumb_and_persists() {
        let (tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();
        lifecycle.record_boot_start(1).unwrap();

        lifecycle.record_boot_pause(1).unwrap();

        // A process that dies now finds nothing armed on its next init.
        let reloaded = reload_at(tmp.path());
        assert_eq!(reloaded.pointers().currently_booting_patch, None);
        assert_eq!(reloaded.pointers().boot_started_at, None);
        // Pausing promotes nothing.
        assert_eq!(reloaded.pointers().last_booted_patch, None);
        assert_eq!(reloaded.pointers().next_boot_patch, Some(1));
        assert!(matches!(
            reloaded.read_state(1),
            Some(PatchState::Installed { .. })
        ));
    }

    #[test]
    fn record_boot_pause_without_breadcrumb_is_a_no_op() {
        let (_tmp, mut lifecycle) = fixture();
        lifecycle.record_boot_pause(1).unwrap();
        assert_eq!(lifecycle.pointers().currently_booting_patch, None);
    }

    #[test]
    fn record_boot_pause_leaves_a_breadcrumb_naming_another_patch() {
        // Another process of the app armed patch 2; this process runs 1.
        let (tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 2, 100);
        lifecycle.pointers.next_boot_patch = Some(2);
        lifecycle.save_pointers().unwrap();
        lifecycle.record_boot_start(2).unwrap();

        lifecycle.record_boot_pause(1).unwrap();

        let reloaded = reload_at(tmp.path());
        assert_eq!(reloaded.pointers().currently_booting_patch, Some(2));
    }

    #[test]
    fn record_boot_resume_arms_breadcrumb_and_persists() {
        let (tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();
        lifecycle.record_boot_start(1).unwrap();
        lifecycle.record_boot_pause(1).unwrap();

        lifecycle.record_boot_resume(1).unwrap();

        let reloaded = reload_at(tmp.path());
        assert_eq!(reloaded.pointers().currently_booting_patch, Some(1));
        assert!(reloaded.pointers().boot_started_at.is_some());
    }

    #[test]
    fn record_boot_resume_arms_running_patch_when_next_boot_moved_on() {
        // record_boot_start insists on next_boot_patch; resume names the
        // patch this process loaded, whatever next_boot says by now.
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.pointers.next_boot_patch = Some(2);
        lifecycle.save_pointers().unwrap();

        lifecycle.record_boot_resume(1).unwrap();

        assert_eq!(lifecycle.pointers().currently_booting_patch, Some(1));
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(2));
    }

    #[test]
    fn record_boot_resume_errs_unless_installed() {
        let (_tmp, mut lifecycle) = fixture();
        // Unknown patch.
        assert!(lifecycle.record_boot_resume(1).is_err());
        // Bad patch: never armed again.
        install_state(&lifecycle, 2, 100);
        lifecycle.mark_bad(2, BadReason::BootCrash).unwrap();
        assert!(lifecycle.record_boot_resume(2).is_err());
        assert_eq!(lifecycle.pointers().currently_booting_patch, None);
    }

    #[test]
    // Ports `patch_manager.rs::record_boot_success_for_patch_tests::deletes_other_patch_artifacts`.
    fn record_boot_success_promotes_and_cleans_older() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        install_state(&lifecycle, 3, 300);
        // Drop a stale compressed download alongside an older patch's
        // state to verify cleanup walks both roots through the cleanup()
        // → forget_dir() chain.
        let dl1 = lifecycle.download_artifact_path(1);
        std::fs::create_dir_all(dl1.parent().unwrap()).unwrap();
        std::fs::write(&dl1, b"stale older download").unwrap();
        // Pretend patch 3 is what we're booting.
        lifecycle.pointers.next_boot_patch = Some(3);
        lifecycle.save_pointers().unwrap();

        lifecycle.record_boot_start(3).unwrap();
        assert_eq!(lifecycle.record_boot_success().unwrap(), Some(3));

        assert_eq!(lifecycle.pointers().last_booted_patch, Some(3));
        assert!(lifecycle.pointers().currently_booting_patch.is_none());
        // Older patches removed entirely by record_boot_success — both
        // the persistent patch dir and the cache-rooted download file.
        assert!(!lifecycle.patch_dir(1).exists());
        assert!(!lifecycle.patch_dir(2).exists());
        assert!(!dl1.exists(), "stale download for older patch removed");
        // Booted patch survives.
        assert!(lifecycle.patch_dir(3).exists());
    }

    #[test]
    fn record_boot_success_keeps_a_lower_next_boot_patch() {
        // Patch 2 is booting when patch 1 is made next boot again; 2's boot
        // success must not delete the patch that boots next.
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 100);
        std::fs::create_dir_all(lifecycle.installed_artifact_path(1).parent().unwrap()).unwrap();
        std::fs::write(lifecycle.installed_artifact_path(1), b"x").unwrap();
        lifecycle.promote_to_next_boot(2, None).unwrap();
        lifecycle.record_boot_start(2).unwrap();
        lifecycle.promote_to_next_boot(1, None).unwrap();

        assert_eq!(lifecycle.record_boot_success().unwrap(), Some(2));

        assert_eq!(lifecycle.pointers().next_boot_patch, Some(1));
        assert_eq!(lifecycle.pointers().last_booted_patch, Some(2));
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Installed { .. })
        ));
        assert!(lifecycle.installed_artifact_path(1).exists());
    }

    #[test]
    fn record_boot_success_keeps_bad_tombstones_for_older() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        install_state(&lifecycle, 3, 300);
        lifecycle.pointers.next_boot_patch = Some(3);
        lifecycle.save_pointers().unwrap();

        // Patch 2 went bad some time ago.
        lifecycle.mark_bad(2, BadReason::BootCrash).unwrap();

        lifecycle.record_boot_start(3).unwrap();
        assert_eq!(lifecycle.record_boot_success().unwrap(), Some(3));

        assert!(!lifecycle.patch_dir(1).exists(), "1 forgotten");
        // Patch 2's tombstone survives older-than cleanup.
        assert!(matches!(
            lifecycle.read_state(2),
            Some(PatchState::Bad { .. })
        ));
        assert!(lifecycle.patch_dir(3).exists());
    }

    #[test]
    // Cleanup-on-boot-success runs `cleanup_orphan_downloads`, which
    // walks `download_root/` and removes anything that doesn't
    // correspond to a `Downloading`/`Downloaded` patch. This test
    // exercises every "remove" branch in one shot: an orphan (no
    // state.json), a stale download (state is `Installed`), and a
    // non-numeric file. Live downloads (`Downloading` /
    // `Downloaded`) are kept.
    fn record_boot_success_sweeps_orphan_and_stale_downloads() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 5, 500);
        lifecycle.pointers.next_boot_patch = Some(5);
        lifecycle.save_pointers().unwrap();

        // Drop four files into download_root with varying states:
        std::fs::create_dir_all(&lifecycle.download_root).unwrap();
        // 1) Orphan: numeric name with no state.json on disk.
        std::fs::write(lifecycle.download_artifact_path(2), b"orphan bytes").unwrap();
        // 2) Stale: numeric name with state.json saying Installed
        //    (record_install_complete should have removed this; this
        //    is the safety net).
        install_state(&lifecycle, 3, 300);
        std::fs::write(lifecycle.download_artifact_path(3), b"stale bytes").unwrap();
        // 3) Non-numeric: garbage in our directory.
        std::fs::write(lifecycle.download_root.join("not_a_number"), b"junk").unwrap();
        // 4) Live: a Downloading patch that should survive.
        lifecycle
            .write_state(
                7,
                &PatchState::Downloading {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: None,
                    expected_size: None,
                    validator: None,
                },
            )
            .unwrap();
        std::fs::write(lifecycle.download_artifact_path(7), b"in flight").unwrap();

        lifecycle.record_boot_start(5).unwrap();
        assert_eq!(lifecycle.record_boot_success().unwrap(), Some(5));

        assert!(
            !lifecycle.download_artifact_path(2).exists(),
            "orphan removed"
        );
        assert!(
            !lifecycle.download_artifact_path(3).exists(),
            "stale Installed download removed"
        );
        assert!(
            !lifecycle.download_root.join("not_a_number").exists(),
            "non-numeric garbage removed"
        );
        assert!(
            lifecycle.download_artifact_path(7).exists(),
            "live Downloading patch's bytes preserved"
        );
    }

    #[test]
    // Ports
    // `patch_manager.rs::record_boot_success_for_patch_tests::deletes_unrecognized_directories_in_patches_dir`.
    // We own `patches/` — anything in it whose name isn't a patch
    // number is corruption / debug residue / leftover-from-prior-code,
    // and the older-than walk takes the opportunity to sweep it up.
    fn record_boot_success_deletes_unrecognized_directories_in_patches_dir() {
        let (_tmp, mut lifecycle) = fixture();
        // Drop a junk directory and a stray file in patches/ before any
        // installs.
        std::fs::create_dir_all(lifecycle.patches_root().join("junk_dir")).unwrap();
        std::fs::write(lifecycle.patches_root().join("not_a_number.txt"), b"x").unwrap();

        install_state(&lifecycle, 3, 300);
        lifecycle.pointers.next_boot_patch = Some(3);
        lifecycle.save_pointers().unwrap();
        lifecycle.record_boot_start(3).unwrap();
        assert_eq!(lifecycle.record_boot_success().unwrap(), Some(3));

        assert!(!lifecycle.patches_root().join("junk_dir").exists());
        assert!(!lifecycle.patches_root().join("not_a_number.txt").exists());
        assert!(lifecycle.patch_dir(3).exists());
    }

    #[test]
    // Ports
    // `patch_manager.rs::fall_back_tests::succeeds_if_deleting_artifacts_fails`.
    // The patch dirs were already deleted out from under us — every
    // delete in mark_bad's cleanup path is graceful so the operation
    // still succeeds and the pointer state is recomputed correctly.
    fn record_boot_failure_succeeds_if_artifact_dirs_are_already_gone() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.pointers.last_booted_patch = Some(1);
        lifecycle.pointers.next_boot_patch = Some(2);
        lifecycle.save_pointers().unwrap();

        // Wipe both patch dirs (state.json and artifact alike) before
        // recording the failure — simulates filesystem-level corruption.
        std::fs::remove_dir_all(lifecycle.patch_dir(1)).unwrap();
        std::fs::remove_dir_all(lifecycle.patch_dir(2)).unwrap();

        // Need to set next_boot=2 manually since record_boot_start
        // requires the matching state, but for this test we skip that
        // and call record_boot_failure directly.
        // record_boot_failure doesn't require currently_booting; clears it.
        lifecycle.record_boot_failure(2).unwrap();

        // Patch 2 transitioned to Bad{BootCrash}; mark_bad recreated
        // its directory just for the tombstone state.json.
        assert!(matches!(
            lifecycle.read_state(2),
            Some(PatchState::Bad { .. })
        ));
        // Patch 1's state file is gone, so recompute can't promote it.
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
        assert_eq!(
            lifecycle.pointers().last_booted_patch,
            None,
            "stale last_booted pointer cleared by recompute"
        );
    }

    #[test]
    // Ports
    // `patch_manager.rs::next_boot_patch_tests::falls_back_to_last_booted_patch_if_still_bootable`
    // and `patch_manager.rs::next_boot_patch_tests::returns_last_booted_patch_if_next_patch_failed_to_boot`
    // and `patch_manager.rs::fall_back_tests::sets_next_patch_to_latest_patch_if_both_are_present`.
    fn record_boot_failure_marks_bad_and_recomputes_next_boot() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        // Pretend 1 was the last-booted, 2 is queued for next boot.
        lifecycle.pointers.last_booted_patch = Some(1);
        lifecycle.pointers.next_boot_patch = Some(2);
        lifecycle.save_pointers().unwrap();

        lifecycle.record_boot_start(2).unwrap();
        lifecycle.record_boot_failure(2).unwrap();
        assert!(matches!(
            lifecycle.read_state(2),
            Some(PatchState::Bad { .. })
        ));
        // Last-booted promoted as the new next-boot.
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(1));
        assert!(lifecycle.pointers().currently_booting_patch.is_none());
    }

    #[test]
    // Ports
    // `patch_manager.rs::fall_back_tests::clears_next_and_last_patches_if_both_fail_validation`,
    // adapted for the new pointer-vs-state separation: `last_booted`'s
    // pointer is *kept* (as a Bad breadcrumb) where the old code cleared
    // it. The functional outcome — `next_boot` becomes None when both
    // candidates are unusable — is the same.
    fn record_boot_failure_clears_next_boot_when_last_booted_is_also_bad() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.mark_bad(1, BadReason::BootCrash).unwrap();
        lifecycle.pointers.last_booted_patch = Some(1);
        lifecycle.pointers.next_boot_patch = Some(2);
        lifecycle.save_pointers().unwrap();

        lifecycle.record_boot_start(2).unwrap();
        lifecycle.record_boot_failure(2).unwrap();

        // Both candidates are Bad; no fallback target → boot base.
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
    }

    #[test]
    fn recompute_next_boot_clears_stale_last_booted() {
        let (_tmp, mut lifecycle) = fixture();
        // last_booted points at a patch we've forgotten — e.g. an older
        // release version was wiped and we're carrying a stale pointer.
        lifecycle.pointers.last_booted_patch = Some(7);
        lifecycle.save_pointers().unwrap();

        lifecycle.recompute_next_boot().unwrap();

        assert_eq!(lifecycle.pointers().last_booted_patch, None);
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
    }

    #[test]
    fn recompute_next_boot_keeps_bad_last_booted_pointer() {
        // A `Bad` patch in last_booted is a useful breadcrumb — recompute
        // shouldn't promote it (next_boot stays None) but shouldn't clear
        // the historical pointer either.
        let (_tmp, mut lifecycle) = fixture();
        lifecycle
            .write_state(
                3,
                &PatchState::Bad {
                    reason: BadReason::BootCrash,
                    hash: None,
                    signature: None,
                    size: None,
                },
            )
            .unwrap();
        lifecycle.pointers.last_booted_patch = Some(3);
        lifecycle.save_pointers().unwrap();

        lifecycle.recompute_next_boot().unwrap();

        assert_eq!(lifecycle.pointers().last_booted_patch, Some(3));
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
    }

    #[test]
    fn detect_boot_crash_on_init_recovers_when_breadcrumb_set() {
        let tmp = TempDir::new().unwrap();
        // First "process": records boot start, then "crashes" without
        // recording success or failure.
        {
            let mut lifecycle = reload_at(tmp.path());
            install_state(&lifecycle, 1, 100);
            lifecycle.pointers.next_boot_patch = Some(1);
            lifecycle.save_pointers().unwrap();
            lifecycle.record_boot_start(1).unwrap();
            // Drop without record_boot_success/failure.
        }
        // Second "process": init detects the breadcrumb and marks Bad.
        let mut lifecycle = reload_at(tmp.path());
        let recovered = lifecycle.detect_boot_crash_on_init().unwrap();
        assert_eq!(recovered, Some(1));
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad { .. })
        ));
        assert!(lifecycle.pointers().currently_booting_patch.is_none());
    }

    #[test]
    fn detect_boot_crash_on_init_is_noop_when_no_breadcrumb() {
        let (_tmp, mut lifecycle) = fixture();
        assert_eq!(lifecycle.detect_boot_crash_on_init().unwrap(), None);
    }

    #[test]
    // Ports
    // `patch_manager.rs::validate_next_boot_patch_tests::clears_next_boot_patch_if_it_is_not_bootable`
    // and the size-mismatch half of
    // `patch_manager.rs::validate_next_boot_patch_tests::strict_mode_detects_tampered_patch_at_boot_time`.
    fn validate_next_boot_patch_marks_bad_on_size_mismatch() {
        let (_tmp, mut lifecycle) = fixture();
        // Install patch 1 with a state.json claiming size=100.
        install_state(&lifecycle, 1, 100);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();
        // Truncate the artifact so it no longer matches.
        std::fs::write(lifecycle.installed_artifact_path(1), b"short").unwrap();

        let result = lifecycle.validate_next_boot_patch(None, PatchVerificationMode::default());
        assert!(result.is_err());
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::ValidationFailed,
                ..
            })
        ));
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
    }

    #[test]
    // Ports
    // `patch_manager.rs::validate_next_boot_patch_tests::does_nothing_if_no_next_boot_patch`
    // and `patch_manager.rs::fall_back_tests::does_nothing_if_no_patch_exists`.
    fn validate_next_boot_patch_is_noop_when_unset() {
        let (_tmp, mut lifecycle) = fixture();
        assert!(lifecycle
            .validate_next_boot_patch(None, PatchVerificationMode::default())
            .is_ok());
    }

    #[test]
    fn validate_next_boot_patch_marks_bad_when_artifact_missing() {
        let (_tmp, mut lifecycle) = fixture();
        // State says Installed but the dlc.vmcode file is gone (e.g.
        // the user cleared app data). Validation should mark Bad.
        lifecycle
            .write_state(
                1,
                &PatchState::Installed {
                    signature: None,
                    size: 100,
                    has_code_artifact: true,
                },
            )
            .unwrap();
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        let result = lifecycle.validate_next_boot_patch(None, PatchVerificationMode::default());
        assert!(result.is_err());
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::ValidationFailed,
                ..
            })
        ));
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
    }

    #[test]
    fn validate_next_boot_patch_marks_bad_when_pointer_targets_non_installed() {
        let (_tmp, mut lifecycle) = fixture();
        // Pointer says boot patch 1, but patch 1 is in Downloading
        // (shouldn't happen in normal flow, but pointers and state can
        // diverge through corruption). Validation should mark Bad.
        lifecycle
            .write_state(
                1,
                &PatchState::Downloading {
                    url: "u".into(),
                    hash: "h".into(),
                    signature: None,
                    expected_size: None,
                    validator: None,
                },
            )
            .unwrap();
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        let result = lifecycle.validate_next_boot_patch(None, PatchVerificationMode::default());
        assert!(result.is_err());
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::ValidationFailed,
                ..
            })
        ));
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
    }

    // base64-encoded RSA public key from the prior `signing.rs` /
    // `patch_manager.rs` test fixtures. Reused here so the Strict-mode
    // happy path can verify a real signature without committing a
    // private key to the repo.
    const TEST_PUBLIC_KEY: &str = "MIIBCgKCAQEA2wdpEGbuvlPsb9i0qYrfMefJnEw1BHTi8SYZTKrXOvJWmEpPE1hWfbkvYzXu5a96gV1yocF3DMwn04VmRlKhC4AhsD0NL0UNhYhotbKG91Kwi1vAXpHhCdz5gQEBw0K1uB4Jz+zK6WK+31PryYpwLwbyXNqXoY8IAAUQ4STsHYV5w+BMSi8pepWMRd7DR9RHcbNOZlJvdBQ5NxvB4JN4dRMq8cC73ez1P9d7Dfwv3TWY+he9EmuXLT2UivZSlHIrGBa7MFfqyUe2ro0F7Te/B0si12itBbWIqycvqcXjeOPNn6WEpqN7IWjb9LUh162JyYaz5Lb/VeeJX8LKtElccwIDAQAB";

    /// Real signature of SHA256(`b"1"`) produced with the private key
    /// matching `TEST_PUBLIC_KEY`. Carried over verbatim from the prior
    /// `patch_manager.rs::SIGNATURE` constant.
    const INFLATED_PATCH_SIGNATURE: &str = "ZGccldv01XqHQ76bXuKV/9EQnNK0Q+reQ9bJHVnGfLldF+BLRx0divgPfKP5Df9BJPA3dw1Z1VortfepmMGebP3kS593l5zoktu9MIepxvRAFWNKE5PDTIIvCL/ddTPEHt6NNCeD6HLOMLzbEX3cFZa+lq3UymGi0aqA5DlXirJBGtopojc9nOXZ22n/qHNZIHEkGcqKbSMSK9oC55whKHnlJTbCXdmSyDc65B4PcgseqJom1riVK3XGW1YMrSpuMAU+CDT7HhdESmI1UtH1bYeBITfRhQztdDTfti2vJTf2Y+lYC99CFiISgD7f1m0KUcC+VnEAMZSYtgxSk6AX2A==";

    /// Test helper: writes an Installed state with a 100-byte artifact
    /// whose hash *won't* match the recorded hash. Suitable for the
    /// failure-path Strict-mode tests — those only need the
    /// signature-verification call to fail somehow (missing /
    /// invalid / bad pub key) and don't exercise the file-hash leg.
    fn install_signed(lifecycle: &PatchLifecycle, n: usize, signature: Option<&str>) {
        let path = lifecycle.installed_artifact_path(n);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; 100]).unwrap();
        lifecycle
            .write_state(
                n,
                &PatchState::Installed {
                    signature: signature.map(String::from),
                    size: 100,
                    has_code_artifact: true,
                },
            )
            .unwrap();
    }

    /// Test helper for the Strict-mode happy path. Writes the 1-byte
    /// artifact `b"1"` and an `Installed` state whose signature matches
    /// SHA256(`b"1"`). Strict validation rehashes the file then verifies
    /// the signature against that hash + the public key.
    fn install_with_valid_signature(lifecycle: &PatchLifecycle, n: usize) {
        let path = lifecycle.installed_artifact_path(n);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"1").unwrap();
        lifecycle
            .write_state(
                n,
                &PatchState::Installed {
                    signature: Some(INFLATED_PATCH_SIGNATURE.to_string()),
                    size: 1,
                    has_code_artifact: true,
                },
            )
            .unwrap();
    }

    #[test]
    // Ports
    // `patch_manager.rs::validate_next_boot_patch_tests::strict_mode_succeeds_with_valid_signature_at_boot_time`.
    fn validate_next_boot_strict_mode_succeeds_with_valid_signature() {
        let (_tmp, mut lifecycle) = fixture();
        install_with_valid_signature(&lifecycle, 1);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        lifecycle
            .validate_next_boot_patch(Some(TEST_PUBLIC_KEY), PatchVerificationMode::Strict)
            .unwrap();
        // Patch survived — still Installed, still next_boot.
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Installed { .. })
        ));
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(1));
    }

    #[test]
    fn validate_next_boot_strict_mode_succeeds_with_no_public_key() {
        // Ports `patch_manager.rs::validate_next_boot_patch_tests::succeeds_with_arbitrary_signature_if_no_public_key`.
        // No public_key configured — Strict mode skips signature
        // verification entirely and just validates size.
        let (_tmp, mut lifecycle) = fixture();
        install_signed(&lifecycle, 1, Some("ignored"));
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        lifecycle
            .validate_next_boot_patch(None, PatchVerificationMode::Strict)
            .unwrap();
        // Patch is still good.
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Installed { .. })
        ));
    }

    #[test]
    fn validate_next_boot_strict_mode_marks_bad_when_signature_missing() {
        // Ports `patch_manager.rs::validate_next_boot_patch_tests::strict_mode_fails_boot_validation_if_signature_missing`.
        // Strict + public_key configured + Installed state has no
        // signature → ValidationFailed.
        let (_tmp, mut lifecycle) = fixture();
        install_signed(&lifecycle, 1, None);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        let result = lifecycle
            .validate_next_boot_patch(Some(TEST_PUBLIC_KEY), PatchVerificationMode::Strict);
        assert!(result.is_err());
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::ValidationFailed,
                ..
            })
        ));
    }

    #[test]
    fn validate_next_boot_strict_mode_marks_bad_when_signature_invalid() {
        // Ports `patch_manager.rs::validate_next_boot_patch_tests::strict_mode_fails_boot_validation_if_signature_invalid`.
        let (_tmp, mut lifecycle) = fixture();
        install_signed(&lifecycle, 1, Some("not_a_valid_signature"));
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        let result = lifecycle
            .validate_next_boot_patch(Some(TEST_PUBLIC_KEY), PatchVerificationMode::Strict);
        assert!(result.is_err());
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::ValidationFailed,
                ..
            })
        ));
    }

    #[test]
    // Ports
    // `patch_manager.rs::record_boot_failure_for_patch_tests::preserves_last_booted_patch_on_failure_but_marks_bad`.
    //
    // Scenario: patch 1 was successfully booted (last_booted=1,
    // next_boot=1). Then patch 1 fails to boot. The new behavior
    // *keeps* the last_booted pointer pointing at 1 — the patch is
    // now Bad{BootCrash} but the historical "this is what last
    // booted" remains as a useful breadcrumb. is_known_bad_patch
    // returns true. next_boot is None (recompute can't promote a
    // Bad patch).
    fn record_boot_failure_keeps_last_booted_pointer_when_failed_patch_was_last_booted() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        lifecycle.pointers.last_booted_patch = Some(1);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        lifecycle.record_boot_start(1).unwrap();
        lifecycle.record_boot_failure(1).unwrap();

        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::BootCrash,
                ..
            })
        ));
        assert_eq!(
            lifecycle.pointers().last_booted_patch,
            Some(1),
            "last_booted breadcrumb preserved even though the patch is now Bad"
        );
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
    }

    #[test]
    fn rolled_back_patch_not_resurrected_when_replacement_fails() {
        // Ports
        // `patch_manager.rs::fall_back_tests::rollback_then_failed_replacement_does_not_resurrect_rolled_back_patch`.
        //
        // Scenario: patch 2 was successfully booted (last_booted=2),
        // server then rolled it back (cleanup forgets it), patch 3 was
        // installed and we're about to boot it. Patch 3 fails to boot.
        // Recompute must not promote 2 — its state.json is gone, so
        // last_booted's stale pointer should be cleared instead.
        let (_tmp, mut lifecycle) = fixture();
        // Pretend patch 2 was booted then rolled back: forget it.
        // (Equivalent to receiving a server rollback for 2.)
        install_state(&lifecycle, 3, 300);
        lifecycle.pointers.last_booted_patch = Some(2); // stale
        lifecycle.pointers.next_boot_patch = Some(3);
        lifecycle.save_pointers().unwrap();

        lifecycle.record_boot_start(3).unwrap();
        lifecycle.record_boot_failure(3).unwrap();

        // Patch 2 is not promoted (its state is gone); next_boot ends
        // up None because there's no usable fallback.
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
        assert_eq!(
            lifecycle.pointers().last_booted_patch,
            None,
            "stale last_booted pointer cleared by recompute"
        );
    }

    #[test]
    fn validate_then_promote_catches_corrupted_last_booted() {
        // Ports
        // `patch_manager.rs::validate_next_boot_patch_tests::does_not_fall_back_to_last_booted_patch_if_corrupted`.
        //
        // Scenario: next_boot fails boot, recompute promotes
        // last_booted, but last_booted's artifact is corrupt (size
        // mismatch). On the next boot attempt, validate catches it
        // and marks Bad — boot falls through to base.
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.pointers.last_booted_patch = Some(1);
        lifecycle.pointers.next_boot_patch = Some(2);
        lifecycle.save_pointers().unwrap();

        // Truncate patch 1's artifact so it'll fail validation later.
        std::fs::write(lifecycle.installed_artifact_path(1), b"short").unwrap();

        // Patch 2 fails to boot.
        lifecycle.record_boot_start(2).unwrap();
        lifecycle.record_boot_failure(2).unwrap();
        // Recompute promoted 1 (state still says Installed), but...
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(1));

        // ...the next boot's validation pass catches the corruption.
        let result = lifecycle.validate_next_boot_patch(None, PatchVerificationMode::default());
        assert!(result.is_err());
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::ValidationFailed,
                ..
            })
        ));
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
    }

    #[test]
    fn validate_next_boot_strict_mode_marks_bad_when_public_key_invalid() {
        // Ports `patch_manager.rs::validate_next_boot_patch_tests::strict_mode_fails_boot_validation_if_public_key_invalid`.
        let (_tmp, mut lifecycle) = fixture();
        install_signed(&lifecycle, 1, Some(INFLATED_PATCH_SIGNATURE));
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();

        // public_key won't decode as base64 RSA → check_signature
        // errors → validate_installed_patch errors → mark Bad.
        let result =
            lifecycle.validate_next_boot_patch(Some("not base64"), PatchVerificationMode::Strict);
        assert!(result.is_err());
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad { .. })
        ));
    }

    #[test]
    // Ports the unbooted-deletion half of
    // `patch_manager.rs::next_boot_patch_tests::adding_patch_deletes_unbooted_patch_not_last_booted`.
    fn promote_to_next_boot_replaces_unbooted_predecessor() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.promote_to_next_boot(1, None).unwrap();
        // Now install 2 and promote it; 1 was never booted (last_booted is
        // None) and should be forgotten.
        lifecycle.promote_to_next_boot(2, None).unwrap();
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(2));
        assert!(!lifecycle.patch_dir(1).exists(), "unbooted 1 forgotten");
    }

    #[test]
    fn promote_to_next_boot_keeps_the_patch_being_booted() {
        // An install that lands while patch 1's first boot is in progress
        // must not retire 1: the engine is running it.
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.promote_to_next_boot(1, None).unwrap();
        lifecycle.record_boot_start(1).unwrap();

        lifecycle.promote_to_next_boot(2, None).unwrap();
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(2));
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Installed { .. })
        ));

        // The boot of 1 succeeds and is recorded; 2 stays next.
        assert_eq!(lifecycle.record_boot_success().unwrap(), Some(1));
        assert_eq!(lifecycle.pointers().last_booted_patch, Some(1));
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(2));
        assert!(lifecycle.installed_artifact_path(1).exists());

        // 1 is retired once a later boot (of 2) succeeds.
        lifecycle.record_boot_start(2).unwrap();
        assert_eq!(lifecycle.record_boot_success().unwrap(), Some(2));
        assert!(!lifecycle.patch_dir(1).exists());
    }

    #[test]
    fn promote_to_next_boot_keeps_the_running_patch_while_paused() {
        // An engine built and not yet run has no breadcrumb armed (paused),
        // but its process loaded 1: an install must not retire it, so the
        // breadcrumb can be armed again when the engine runs.
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.promote_to_next_boot(1, None).unwrap();
        lifecycle.record_boot_start(1).unwrap();
        lifecycle.record_boot_pause(1).unwrap();

        lifecycle.promote_to_next_boot(2, Some(1)).unwrap();
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Installed { .. })
        ));
        lifecycle.record_boot_resume(1).unwrap();
        assert_eq!(lifecycle.pointers().currently_booting_patch, Some(1));
    }

    #[test]
    fn promote_during_boot_then_crash_marks_only_the_booted_patch_bad() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.promote_to_next_boot(1, None).unwrap();
        lifecycle.record_boot_start(1).unwrap();
        lifecycle.promote_to_next_boot(2, Some(1)).unwrap();

        // The process dies booting 1; the next init finds the breadcrumb.
        assert_eq!(lifecycle.detect_boot_crash_on_init().unwrap(), Some(1));
        assert!(matches!(
            lifecycle.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::BootCrash,
                ..
            })
        ));
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(2));
    }

    #[test]
    fn uninstall_of_the_booting_patch_removes_it_and_clears_the_breadcrumb() {
        let (tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        lifecycle.promote_to_next_boot(1, None).unwrap();
        lifecycle.record_boot_start(1).unwrap();

        lifecycle.uninstall(1).unwrap();
        assert!(!lifecycle.patch_dir(1).exists());
        assert_eq!(lifecycle.pointers().currently_booting_patch, None);
        assert_eq!(lifecycle.pointers().boot_started_at, None);
        assert_eq!(lifecycle.pointers().next_boot_patch, None);
        let reloaded = reload_at(tmp.path());
        assert_eq!(reloaded.pointers().currently_booting_patch, None);

        // Success afterwards has nothing to record.
        assert!(lifecycle.record_boot_success().is_err());
        assert_eq!(lifecycle.pointers().last_booted_patch, None);
    }

    #[test]
    fn uninstall_of_another_patch_keeps_the_breadcrumb() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.promote_to_next_boot(1, None).unwrap();
        lifecycle.record_boot_start(1).unwrap();

        lifecycle.uninstall(2).unwrap();
        assert_eq!(lifecycle.pointers().currently_booting_patch, Some(1));
    }

    #[test]
    fn record_boot_success_records_only_an_installed_patch() {
        // The breadcrumb names 1, but 1 went Bad since the boot started:
        // success clears the breadcrumb and records nothing, leaving
        // last_booted and other patches alone.
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.pointers.last_booted_patch = Some(2);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();
        lifecycle.record_boot_start(1).unwrap();
        lifecycle.mark_bad(1, BadReason::ValidationFailed).unwrap();

        assert_eq!(lifecycle.record_boot_success().unwrap(), None);
        assert_eq!(lifecycle.pointers().currently_booting_patch, None);
        assert_eq!(lifecycle.pointers().last_booted_patch, Some(2));
        assert!(lifecycle.installed_artifact_path(2).exists());
    }

    #[test]
    // Ports the preservation half of
    // `patch_manager.rs::next_boot_patch_tests::adding_patch_deletes_unbooted_patch_not_last_booted`
    // and the running-patch protection in
    // `patch_manager.rs::record_boot_failure_for_patch_tests::preserves_last_booted_patch_on_failure_but_marks_bad`.
    fn promote_to_next_boot_preserves_last_booted_patch() {
        let (_tmp, mut lifecycle) = fixture();
        install_state(&lifecycle, 1, 100);
        install_state(&lifecycle, 2, 200);
        lifecycle.pointers.last_booted_patch = Some(1);
        lifecycle.pointers.next_boot_patch = Some(1);
        lifecycle.save_pointers().unwrap();
        // Now install 2 and promote it; 1 is last_booted so survives.
        lifecycle.promote_to_next_boot(2, None).unwrap();
        assert_eq!(lifecycle.pointers().next_boot_patch, Some(2));
        assert!(lifecycle.patch_dir(1).exists(), "last_booted 1 preserved");
    }

    #[test]
    fn promote_to_next_boot_requires_installed() {
        let (_tmp, mut lifecycle) = fixture();
        assert!(lifecycle.promote_to_next_boot(1, None).is_err());
    }

    const TEST_ASSET_HASH: &str =
        "68e656b251e67e8358bef8483ab0d51c6619f3e7a1a9f0e75838d41ff368f728";

    fn write_patch_assets(
        lifecycle: &PatchLifecycle,
        n: usize,
        key: &str,
        bytes: &[u8],
        size: u64,
    ) {
        let dir = lifecycle.installed_assets_dir(n);
        let path = asset_manifest::asset_path_for_key(&asset_manifest::asset_files_path(&dir), key)
            .unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let manifest = format!(
            r#"{{"version":1,"assets":{{"{key}":{{"hash":"{TEST_ASSET_HASH}","size":{size},"encoding":"whole"}}}}}}"#
        );
        std::fs::write(asset_manifest::manifest_path(&dir), manifest).unwrap();
    }

    #[test]
    fn installed_has_code_artifact_serialization_preserves_legacy_json() {
        let with_code = PatchState::Installed {
            signature: None,
            size: 5,
            has_code_artifact: true,
        };
        let json = serde_json::to_string(&with_code).unwrap();
        assert!(!json.contains("has_code_artifact"));
        assert_eq!(
            serde_json::from_str::<PatchState>(&json).unwrap(),
            with_code
        );

        let asset_only = PatchState::Installed {
            signature: None,
            size: 0,
            has_code_artifact: false,
        };
        let asset_json = serde_json::to_string(&asset_only).unwrap();
        assert!(asset_json.contains("\"has_code_artifact\":false"));
        assert_eq!(
            serde_json::from_str::<PatchState>(&asset_json).unwrap(),
            asset_only
        );
    }

    #[test]
    fn validate_and_deferred_rollback_assets() {
        let (_tmp, mut lc) = fixture();
        lc.record_asset_only_install_complete(1).unwrap();
        assert!(matches!(
            lc.read_state(1),
            Some(PatchState::Installed {
                has_code_artifact: false,
                ..
            })
        ));
        // Bytes mismatch TEST_ASSET_HASH: boot validation checks size without SHA-256 reads.
        write_patch_assets(&lc, 1, "assets/logo.png", b"12345", 5);
        lc.promote_to_next_boot(1, None).unwrap();
        lc.validate_next_boot_patch(None, PatchVerificationMode::Strict)
            .unwrap();

        // Corrupt asset size fails validation and marks patch Bad.
        let asset = lc
            .installed_assets_root(1)
            .unwrap()
            .join("files/assets/logo.png");
        std::fs::write(&asset, b"12").unwrap();
        assert!(lc
            .validate_next_boot_patch(None, PatchVerificationMode::default())
            .is_err());
        assert!(matches!(
            lc.read_state(1),
            Some(PatchState::Bad {
                reason: BadReason::ValidationFailed,
                ..
            })
        ));

        // Live rollback of running patch keeps assets until cold-boot cleanup.
        install_state(&lc, 2, 5);
        write_patch_assets(&lc, 2, "assets/logo.png", b"hello", 5);
        lc.promote_to_next_boot(2, None).unwrap();
        lc.record_boot_start(2).unwrap();
        lc.uninstall_preserving_running_assets(2, Some(2)).unwrap();
        assert!(lc.read_state(2).is_none());
        assert_eq!(lc.pointers().next_boot_patch, None);
        assert!(!lc.installed_artifact_path(2).exists());
        assert!(lc.installed_assets_root(2).is_some());

        lc.cleanup_unreferenced_patch_dirs();
        assert!(!lc.patch_dir(2).exists());
        assert!(matches!(lc.read_state(1), Some(PatchState::Bad { .. })));
    }

    #[test]
    fn place_install_replaces_what_a_dead_install_left() {
        let (tmp, lc) = fixture();
        std::fs::create_dir_all(lc.installed_assets_dir(1).join("files")).unwrap();
        std::fs::write(lc.installed_assets_dir(1).join("old"), b"old").unwrap();
        std::fs::write(lc.installed_artifact_path(1), b"old").unwrap();

        let install = create_install_dir(tmp.path(), 1).unwrap();
        std::fs::write(staged_artifact_path(&install), b"new").unwrap();
        std::fs::create_dir_all(staged_assets_dir(&install)).unwrap();
        std::fs::write(staged_assets_dir(&install).join("new"), b"new").unwrap();
        std::fs::write(
            asset_manifest::manifest_path(&staged_assets_dir(&install)),
            b"{}",
        )
        .unwrap();
        lc.place_install(1, &install, true, true).unwrap();

        assert_eq!(
            std::fs::read(lc.installed_artifact_path(1)).unwrap(),
            b"new"
        );
        assert!(lc.installed_assets_dir(1).join("new").exists());
        assert!(!lc.installed_assets_dir(1).join("old").exists());
        // The old assets wait in the install directory, removed with it.
        assert!(install.join("replaced-assets/old").exists());
    }

    #[test]
    fn place_install_errs_when_the_staged_assets_have_no_manifest() {
        let (tmp, lc) = fixture();
        let install = create_install_dir(tmp.path(), 1).unwrap();
        // What a launch cleanup mid-staging leaves: later assets, no manifest.
        let files = asset_manifest::asset_files_path(&staged_assets_dir(&install));
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("late"), b"late").unwrap();
        assert!(lc.place_install(1, &install, false, true).is_err());
        assert!(!lc.installed_assets_dir(1).exists());
    }

    #[test]
    fn place_install_errs_when_the_staged_artifact_is_gone() {
        let (tmp, lc) = fixture();
        let install = create_install_dir(tmp.path(), 1).unwrap();
        assert!(lc.place_install(1, &install, true, false).is_err());
        assert!(!lc.installed_artifact_path(1).exists());
    }

    #[cfg(unix)] // Windows doesn't open a directory to set its time.
    #[test]
    fn cleanup_stale_install_dirs_removes_only_old_install_dirs() {
        let (tmp, lc) = fixture();
        let young = create_install_dir(tmp.path(), 1).unwrap();
        let old = create_install_dir(tmp.path(), 1).unwrap();
        let other = tmp.path().join("other");
        std::fs::create_dir(&other).unwrap();
        for dir in [&old, &other] {
            std::fs::File::open(dir)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - STALE_INSTALL_AGE)
                .unwrap();
        }
        lc.cleanup_stale_install_dirs();
        assert!(young.exists());
        assert!(!old.exists());
        assert!(other.exists());
    }
}
