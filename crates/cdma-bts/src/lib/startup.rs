//! Process bootstrap for the BTS binary.
//!
//! Config-directory resolution and log-filter policy are shared with every
//! other component. The BTS config file name and its profile lookup are local.

use std::path::{Path, PathBuf};

use cdma_common::error::Error;

pub use cdma_common::startup::{
    CONFIG_DIR_ENV, DEFAULT_CONFIG_DIR, DEFAULT_LOG_FILTER, init_logging, resolve_config_dir,
    wait_for_shutdown,
};

/// BTS node config file name within the config directory.
pub const BTS_CONFIG_FILENAME: &str = "bts.json";

/// Resolves a BTS profile with [`cdma_common::config_load::resolve_profile_path`].
pub fn resolve_bts_profile_path(config_dir: &Path, profile: &str) -> Result<PathBuf, Error> {
    Ok(cdma_common::config_load::resolve_profile_path(
        config_dir, "bts", profile,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bts_profile_path_uses_config_directory() {
        let path = resolve_bts_profile_path(Path::new("config"), "sprint").expect("valid profile");
        assert_eq!(path, Path::new("config").join("bts.sprint.json"));
    }

    #[test]
    fn bts_profile_name_rejects_paths() {
        for profile in [
            "../evil",
            "UPPER",
            "",
            "/abs",
            "one-radio/",
            "a//b",
            "a/../b",
        ] {
            assert!(
                resolve_bts_profile_path(Path::new("config"), profile).is_err(),
                "{profile:?}"
            );
        }
    }

    #[test]
    fn bts_profile_in_a_subdirectory() {
        let dir = std::env::temp_dir().join(format!("bts-profile-subdir-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("one-radio")).expect("create profile dir");
        assert_eq!(
            resolve_bts_profile_path(&dir, "one-radio/cell2").expect("valid profile"),
            dir.join("one-radio").join("bts.cell2.json")
        );
        assert_eq!(
            resolve_bts_profile_path(&dir, "one-radio").expect("valid profile"),
            dir.join("one-radio").join("bts.json")
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
