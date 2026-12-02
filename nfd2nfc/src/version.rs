use std::time::Duration;

/// How long the release check may take, end to end (DNS lookup to the body).
pub const RELEASE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// The latest release on GitHub (without the `v`), or `None` if it could not be
/// checked within `RELEASE_CHECK_TIMEOUT`.
pub fn latest_release() -> Option<String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(RELEASE_CHECK_TIMEOUT))
        .build()
        .into();
    let resp = agent
        .get("https://api.github.com/repos/elgar328/nfd2nfc/releases/latest")
        .header("User-Agent", "nfd2nfc")
        .call()
        .ok()?;
    let json: serde_json::Value = resp.into_body().read_json().ok()?;
    let tag = json.get("tag_name")?.as_str()?;
    Some(tag.strip_prefix('v').unwrap_or(tag).to_string())
}

/// Whether `latest` is newer than this build (a `-dev` build counts as its release).
pub fn is_newer_than_current(latest: &str) -> bool {
    is_newer(latest, env!("CARGO_PKG_VERSION").trim_end_matches("-dev"))
}

/// Compare two semver strings. Returns true if `latest` is strictly newer than `current`.
/// A pre-release (`3.0.0-rc.1`) is older than its release (`3.0.0`); pre-releases of
/// the same version are not ordered among themselves.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let key = |s: &str| -> (u64, u64, u64, bool) {
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (s, None),
        };
        let mut parts = core.split('.');
        let mut next = || parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        (next(), next(), next(), pre.is_none())
    };
    key(latest) > key(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_newer() {
        assert!(is_newer("2.0.1", "2.0.0"));
        assert!(is_newer("2.1.0", "2.0.9"));
        assert!(is_newer("3.0.0", "2.9.9"));
        assert!(!is_newer("2.0.0", "2.0.0"));
        assert!(!is_newer("1.9.9", "2.0.0"));
        assert!(!is_newer("2.0.0", "2.0.1"));
    }

    #[test]
    fn a_release_is_newer_than_its_pre_releases() {
        assert!(is_newer("3.0.0", "3.0.0-rc.1"));
        assert!(is_newer("3.0.1", "3.0.0-rc.1"));
        assert!(!is_newer("3.0.0-rc.2", "3.0.0"));
        assert!(!is_newer("3.0.0-rc.2", "3.0.0-rc.1"));
        assert!(!is_newer("2.9.9", "3.0.0-rc.1"));
    }
}
