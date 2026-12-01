/// The latest release on GitHub (without the `v`), or `None` if it could not be
/// checked.
pub fn latest_release() -> Option<String> {
    let resp = ureq::get("https://api.github.com/repos/elgar328/nfd2nfc/releases/latest")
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
pub fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> (u64, u64, u64) {
        let mut parts = s.split('.');
        let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        (major, minor, patch)
    };
    parse(latest) > parse(current)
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
}
