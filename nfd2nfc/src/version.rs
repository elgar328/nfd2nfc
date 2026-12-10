use std::process::{Command, Stdio};
use std::time::Duration;

/// How long the release check may take, end to end (DNS lookup to the body).
pub const RELEASE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

const RELEASES_LATEST: &str = "https://api.github.com/repos/elgar328/nfd2nfc/releases/latest";

/// The latest release on GitHub (without the `v`), or `None` if it could not be
/// checked within `RELEASE_CHECK_TIMEOUT`.
pub fn latest_release() -> Option<String> {
    release_from(release_request(RELEASES_LATEST))
}

/// The release a request prints, if it succeeds (tests run a shell instead of curl).
fn release_from(mut request: Command) -> Option<String> {
    let out = request.output().ok()?;
    if !out.status.success() {
        return None;
    }
    release_from_json(&out.stdout)
}

/// The macOS curl (by path, so PATH cannot pick another one), without the user's
/// curlrc (`-q` works only as the first argument), https only (redirects too),
/// failing on an HTTP error.
fn release_request(url: &str) -> Command {
    let mut cmd = Command::new("/usr/bin/curl");
    cmd.args([
        "-q",
        "--silent",
        "--fail",
        "--location",
        "--proto",
        "=https",
    ])
    .arg("--max-time")
    .arg(RELEASE_CHECK_TIMEOUT.as_secs_f64().to_string())
    .args(["--max-filesize", "1M", "--user-agent", "nfd2nfc", url])
    .stdin(Stdio::null())
    .stderr(Stdio::null());
    cmd
}

/// The version in a GitHub release JSON (`tag_name` without the `v`).
fn release_from_json(body: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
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

    #[test]
    fn release_version_from_json() {
        let get = |s: &str| release_from_json(s.as_bytes());
        assert_eq!(
            get(r#"{"tag_name":"v3.0.2","name":"x"}"#).as_deref(),
            Some("3.0.2")
        );
        assert_eq!(get(r#"{"tag_name":"3.0.2"}"#).as_deref(), Some("3.0.2"));
        assert_eq!(get(r#"{"name":"v3.0.2"}"#), None);
        assert_eq!(get(r#"{"tag_name":302}"#), None);
        assert_eq!(get("<html>rate limited</html>"), None);
        assert_eq!(get(""), None);
    }

    #[test]
    fn release_request_uses_the_system_curl_without_curlrc() {
        let cmd = release_request(RELEASES_LATEST);
        assert_eq!(cmd.get_program(), "/usr/bin/curl");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args.first(), Some(&"-q"));
        let i = args.iter().position(|a| *a == "--max-time").unwrap();
        assert_eq!(args[i + 1], "5");
        assert_eq!(args.last(), Some(&RELEASES_LATEST));
    }

    /// The real curl takes every option: an http URL is then refused by `--proto`
    /// (exit 1, no network), while an unknown or badly used option exits with 2.
    #[test]
    fn curl_accepts_the_options() {
        let out = release_request("http://127.0.0.1:9/").output().unwrap();
        assert_eq!(out.status.code(), Some(1));
    }

    #[test]
    fn release_only_from_a_request_that_succeeds() {
        let sh = |script: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]);
            cmd
        };
        let json = r#"echo '{"tag_name":"v9.0.0"}'"#;
        assert_eq!(release_from(sh(json)).as_deref(), Some("9.0.0"));
        // curl --fail exits with 22 on an HTTP error, whatever it printed.
        assert_eq!(release_from(sh(&format!("{json}; exit 22"))), None);
        assert_eq!(release_from(Command::new("/nonexistent/curl")), None);
    }
}
