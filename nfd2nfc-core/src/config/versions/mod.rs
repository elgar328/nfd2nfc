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
//! 3. Add the new type to `Parsed` and an arm in `parse_only` that parses N+1. In
//!    [`parse`], make every older version upgrade through each step up to N+1.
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
        Some(toml::Value::Integer(n)) if *n > i64::from(CURRENT_VERSION) => {
            Err(ConfigError::TooNew(*n as u64))
        }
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

/// The `config_version` written at the top level of `text`, read from the text
/// itself, for a file that does not parse. Only lines before the first table header
/// are looked at. The key may be bare or quoted; the value must be a whole number,
/// optionally followed by a comment (a line with "4.0" or "4abc" is skipped). A
/// number too large for `u64` reads as `u64::MAX` (newer than any version).
fn declared_version(text: &str) -> Option<u64> {
    let keys = [
        VERSION_KEY.to_string(),
        format!("\"{VERSION_KEY}\""),
        format!("'{VERSION_KEY}'"),
    ];
    text.lines()
        .map(str::trim_start)
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| {
            let rest = keys.iter().find_map(|k| line.strip_prefix(k.as_str()))?;
            let rest = rest.trim_start().strip_prefix('=')?.trim_start();
            let end = rest
                .find(|c: char| !(c.is_ascii_digit() || c == '_'))
                .unwrap_or(rest.len());
            let (number, after) = rest.split_at(end);
            let after = after.trim_start();
            if !(after.is_empty() || after.starts_with('#')) {
                return None;
            }
            let digits: String = number.chars().filter(|c| *c != '_').collect();
            // All digits: parsing fails only when the number is too large.
            (!digits.is_empty()).then(|| digits.parse().unwrap_or(u64::MAX))
        })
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

/// A file of a supported version, parsed but not upgraded.
enum Parsed {
    V2(v2::File),
    V3(v3::File),
}

/// Parse config text of any supported version without upgrading it (an upgrade from
/// 2.x reads the file system).
fn parse_only(content: &str) -> Result<(Parsed, u32), ConfigError> {
    let table: toml::Table = toml::from_str(content).map_err(|e| {
        // A newer version's file that no longer parses must still never be replaced.
        match declared_version(content) {
            Some(v) if v > u64::from(CURRENT_VERSION) => ConfigError::TooNew(v),
            _ => e.into(),
        }
    })?;
    let version = detect_version(&table)?;
    let parsed = match version {
        2 => Parsed::V2(v2::File::parse(content)?),
        3 => Parsed::V3(v3::File::parse(content)?),
        v if v > CURRENT_VERSION => return Err(ConfigError::TooNew(v.into())),
        v => return Err(ConfigError::UnsupportedVersion(v)),
    };
    Ok((parsed, version))
}

/// The version `content` was written in, checked as fully as [`parse`] checks it
/// (the same errors), without upgrading it.
pub(super) fn version(content: &str) -> Result<u32, ConfigError> {
    parse_only(content).map(|(_, version)| version)
}

/// Parse config text of any supported version and upgrade it to the current one.
/// Returns the current-version file and the version it was written in.
pub(super) fn parse(content: &str) -> Result<(Current, u32), ConfigError> {
    let (parsed, version) = parse_only(content)?;
    let current = match parsed {
        Parsed::V2(file) => file.upgrade(),
        Parsed::V3(file) => file,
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
        assert!(matches!(
            version_of("config_version = 99999999999"),
            Err(ConfigError::TooNew(99999999999))
        ));
        for bad in [
            "config_version = \"x\"",
            "config_version = -1",
            "config_version = 3.5",
        ] {
            assert!(
                matches!(version_of(bad), Err(ConfigError::InvalidVersion(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn newer_file_that_does_not_parse_is_too_new() {
        assert!(matches!(
            version_of("config_version = 4\nx = 1\nx = 2\n"),
            Err(ConfigError::TooNew(4))
        ));
        assert!(matches!(
            version_of("# note\n  config_version=1_0 # comment\nbad =\n"),
            Err(ConfigError::TooNew(10))
        ));
        assert!(matches!(
            version_of("\"config_version\" = 4\nbad =\n"),
            Err(ConfigError::TooNew(4))
        ));
        assert!(matches!(
            version_of("'config_version' = 5\nbad =\n"),
            Err(ConfigError::TooNew(5))
        ));
        assert!(matches!(
            version_of("config_version = 4\t# c\nbad =\n"),
            Err(ConfigError::TooNew(4))
        ));
        assert!(matches!(
            version_of("config_version = 123456789012345678901234567890\n"),
            Err(ConfigError::TooNew(u64::MAX))
        ));
        // Not at the top level, or not newer: the parse error stands.
        for text in [
            "[t]\nconfig_version = 9\nbad =\n",
            "config_version = 3\nbad =\n",
            "config_version = x\nbad =\n",
            "config_versions = 9\nbad =\n",
            "bad =\n",
            // Not a whole number: this line gives no version.
            "config_version = 4.0\nbad =\n",
            "config_version = 4abc\nbad =\n",
            "config_version = 4 5\nbad =\n",
        ] {
            assert!(
                matches!(version_of(text), Err(ConfigError::Parse(_))),
                "{text}"
            );
        }
    }

    /// `version` gives what `parse` gives, errors included.
    #[test]
    fn version_agrees_with_parse() {
        for text in [
            include_str!("fixtures/v2_basic.toml"),
            include_str!("fixtures/v2_duplicates.toml"),
            include_str!("fixtures/v3_unversioned.toml"),
            include_str!("fixtures/v3_basic.toml"),
            "",
            "config_version = 99",
            "config_version = 2",
            "config_version = 3.5",
            "config_version = 4\nbad =\n",
            "bad =",
            "[[paths]]\npath = \"/a\"\naction = \"bogus\"\n",
            "[[paths]]\npath = \"/a\"\naction = \"watch\"\nmode = \"bogus\"\n",
        ] {
            assert_eq!(
                format!("{:?}", version(text)),
                format!("{:?}", parse(text).map(|(_, v)| v)),
                "{text}"
            );
        }
        assert!(version("[[paths]]\npath = \"/a\"\naction = \"bogus\"\n").is_err());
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
    fn v2_duplicates_keep_only_the_applied_entry() {
        let (file, _) = parse(include_str!("fixtures/v2_duplicates.toml")).unwrap();
        let paths: Vec<(&str, v3::Action)> = file
            .paths
            .iter()
            .map(|e| (e.path.as_str(), e.action))
            .collect();
        assert_eq!(
            paths,
            [
                ("/nonexistent/o", v3::Action::Watch),
                ("/nonexistent/d/", v3::Action::Watch),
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
