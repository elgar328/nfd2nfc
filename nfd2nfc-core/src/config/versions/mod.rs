//! Config file formats, one module per version.
//!
//! Each `vN` module holds the serde types of one file format. Once a newer version
//! exists, the older module is frozen: it keeps describing exactly what that version
//! wrote, so old files keep loading the same way.
//!
//! The version is read from the top-level `config_version` key. Files written before
//! the key existed are told apart by shape in [`detect_version`], the only place that
//! guesses.
//!
//! # Adding version N+1
//! 1. Leave `vN.rs` as it is and add `vN+1.rs` with the new types and a `parse`.
//! 2. Add `vN::File::upgrade(self) -> vN+1::File`.
//! 3. In [`parse`], make every older version upgrade through each step up to N+1,
//!    and add an arm that parses N+1 directly.
//! 4. Bump [`CURRENT_VERSION`] and point [`Current`] at the new type, then update the
//!    model conversion and the writer in `config.rs`.
//! 5. Add a fixture for the new version and keep the old fixtures passing.

pub(super) mod v2;
pub(super) mod v3;

use super::ConfigError;

/// Version written by this build.
pub const CURRENT_VERSION: u32 = 3;

/// First version that stores `config_version` in the file.
const FIRST_VERSIONED: u32 = 3;

pub(super) const VERSION_KEY: &str = "config_version";

/// File type of the current version.
pub(super) type Current = v3::File;

/// Read the file's format version.
///
/// Without `config_version`, a `[[paths]]` entry with a `mode` key means 2.x,
/// otherwise the file is a 3.0 file written before the key existed.
pub(super) fn detect_version(table: &toml::Table) -> Result<u32, ConfigError> {
    match table.get(VERSION_KEY) {
        Some(toml::Value::Integer(n)) => {
            let v = u32::try_from(*n).map_err(|_| ConfigError::InvalidVersion(n.to_string()))?;
            if v < FIRST_VERSIONED {
                Err(ConfigError::UnsupportedVersion(v))
            } else {
                Ok(v)
            }
        }
        Some(other) => Err(ConfigError::InvalidVersion(other.to_string())),
        None if has_legacy_mode(table) => Ok(2),
        None => Ok(FIRST_VERSIONED),
    }
}

fn has_legacy_mode(table: &toml::Table) -> bool {
    table
        .get("paths")
        .and_then(|p| p.as_array())
        .is_some_and(|arr| {
            arr.iter()
                .any(|e| e.as_table().is_some_and(|t| t.contains_key("mode")))
        })
}

/// Parse config text of any supported version and upgrade it to the current one.
/// Returns the current-version file and the version it was written in.
pub(super) fn parse(content: &str) -> Result<(Current, u32), ConfigError> {
    let table: toml::Table = toml::from_str(content)?;
    let version = detect_version(&table)?;
    let current = match version {
        2 => v2::File::parse(content)?.upgrade(),
        3 => v3::File::parse(content)?,
        v if v > CURRENT_VERSION => return Err(ConfigError::TooNew(v)),
        v => return Err(ConfigError::UnsupportedVersion(v)),
    };
    Ok((current, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version_of(text: &str) -> Result<u32, ConfigError> {
        parse(text).map(|(_, v)| v)
    }

    #[test]
    fn detects_versions() {
        assert_eq!(
            version_of(include_str!("fixtures/v2_basic.toml")).unwrap(),
            2
        );
        assert_eq!(
            version_of(include_str!("fixtures/v3_unversioned.toml")).unwrap(),
            3
        );
        assert_eq!(
            version_of(include_str!("fixtures/v3_basic.toml")).unwrap(),
            3
        );
        assert_eq!(version_of("").unwrap(), 3);
    }

    #[test]
    fn rejects_bad_versions() {
        assert!(matches!(
            version_of("config_version = 99"),
            Err(ConfigError::TooNew(99))
        ));
        assert!(matches!(
            version_of("config_version = 2"),
            Err(ConfigError::UnsupportedVersion(2))
        ));
        for bad in [
            "config_version = \"x\"",
            "config_version = -1",
            "config_version = 3.5",
            "config_version = 99999999999",
        ] {
            assert!(
                matches!(version_of(bad), Err(ConfigError::InvalidVersion(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn v2_path_text_is_trimmed() {
        let text = r#"
[[paths]]
path = " ~/a "
action = "watch"
mode = "recursive"

[[paths]]
path = "\t/b\n"
action = "ignore"
mode = "recursive"
"#;
        let (file, version) = parse(text).unwrap();
        assert_eq!(version, 2);
        let paths: Vec<&str> = file.paths.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["~/a", "/b"]);
    }

    #[test]
    fn v2_duplicates_keep_the_applied_entry_first() {
        let (file, _) = parse(include_str!("fixtures/v2_duplicates.toml")).unwrap();
        let paths: Vec<(&str, v3::Action)> = file
            .paths
            .iter()
            .map(|e| (e.path.as_str(), e.action))
            .collect();
        assert_eq!(
            paths,
            [
                ("/nonexistent/d/", v3::Action::Watch),
                ("/nonexistent/d", v3::Action::WatchTopLevel),
                ("/nonexistent/o", v3::Action::Watch),
                ("/nonexistent/d", v3::Action::Exclude),
            ]
        );
    }

    #[test]
    fn all_fixtures_upgrade_to_the_same_file() {
        let (v2, _) = parse(include_str!("fixtures/v2_basic.toml")).unwrap();
        let (v3u, _) = parse(include_str!("fixtures/v3_unversioned.toml")).unwrap();
        let (v3, _) = parse(include_str!("fixtures/v3_basic.toml")).unwrap();
        assert_eq!(v2, v3u);
        assert_eq!(v3u, v3.without_version());
    }
}
