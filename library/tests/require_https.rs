//! The updater as it ships: built without `cfg(test)` and, under a plain
//! `cargo test`, without the `allow-http` feature, so this checks the
//! default that release and engine builds get.
#![cfg(not(feature = "allow-http"))]

use updater::{AppConfig, ExternalFileProvider, InitError, ReadSeek};

#[derive(Debug)]
struct NoFiles;

impl ExternalFileProvider for NoFiles {
    fn open(&self) -> anyhow::Result<Box<dyn ReadSeek>> {
        anyhow::bail!("no files")
    }
}

fn init(dir: &std::path::Path, base_url: &str) -> Result<(), InitError> {
    let dir = dir.to_str().unwrap().to_string();
    updater::init(
        AppConfig {
            app_storage_dir: dir.clone(),
            code_cache_dir: dir.clone(),
            release_version: "1.0.0+1".to_string(),
            host_bundle_id: None,
            original_libapp_paths: vec![format!("{dir}/lib/arch/libapp.so")],
        },
        Box::new(NoFiles),
        &format!("app_id: test_app\nbase_url: {base_url}\n"),
    )
}

#[test]
fn a_release_build_refuses_a_base_url_that_is_not_https() {
    let dir = tempfile::tempdir().unwrap();
    for url in ["http://10.0.2.2:8080", "ftp://example.com", "example.com"] {
        assert_eq!(
            init(dir.path(), url),
            Err(InitError::InvalidArgument(
                "base_url".to_string(),
                url.to_string()
            )),
        );
    }
    assert_eq!(init(dir.path(), "https://example.com"), Ok(()));
}
