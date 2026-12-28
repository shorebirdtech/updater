// This is a required file for rust libraries which declares what files are
// part of the library and what interfaces are public from the library.

#[macro_use]
mod logging_macros;

// Declare that the c_api.rs file exists and is a public sub-namespace.
// C doesn't care about the namespaces, but Rust does.
pub mod c_api;

// Declare other .rs file/module exists, but make them private.
mod boot_watch;
mod cache;
mod config;
mod crash_point;
mod crash_reporting;
#[cfg(unix)]
mod crash_stack;
mod engine_callbacks;
mod events;
mod file_errors;
mod http;
mod logging;
mod network;
mod time;
mod updater;
mod updater_lock;
mod yaml;

#[cfg(any(target_os = "android", test))]
mod android;

#[cfg(test)]
mod test_utils;

#[cfg(any(test, feature = "test-hooks"))]
mod test_engine_callbacks;

/// Engine callbacks for driving the updater without an engine; see
/// `test_engine_callbacks`.
#[cfg(feature = "test-hooks")]
pub use test_engine_callbacks::callbacks as testing_engine_callbacks;

/// Waits for event flushes the updater started on background threads, so a
/// test can check the state they leave on disk.
#[cfg(feature = "test-hooks")]
pub use updater::testing_wait_for_event_flushes;

/// Records a fatal signal as the signal handler would, so a test can crash a
/// boot; see `boot_watch`.
#[cfg(feature = "test-hooks")]
pub use boot_watch::testing_record_fatal_signal;

// Take all public items from the updater namespace and make them public.
pub use self::updater::*;

#[cfg(test)]
extern crate tempfile;
