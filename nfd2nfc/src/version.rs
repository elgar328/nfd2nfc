use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the update check may take, end to end (DNS lookup to the body), both
/// requests included.
pub const RELEASE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Time kept back from each request, so the check ends before a caller that waits
/// `RELEASE_CHECK_TIMEOUT` from a moment earlier gives up on it; also the shortest
/// Homebrew request worth making.
const CHECK_MARGIN: Duration = Duration::from_millis(500);

const RELEASES_LATEST: &str = "https://api.github.com/repos/elgar328/nfd2nfc/releases/latest";

const HOMEBREW_FORMULA: &str = "https://formulae.brew.sh/api/formula/nfd2nfc.json";

/// What the update check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// No release newer than this build (the latest release).
    UpToDate(String),
    /// A newer release that `brew upgrade` installs (or, when Homebrew could not be
    /// asked, the latest release).
    Available(String),
    /// A newer release on GitHub that Homebrew does not have yet.
    ComingToHomebrew(String),
}

impl Update {
    pub fn is_up_to_date(&self) -> bool {
        matches!(self, Update::UpToDate(_))
    }
}

/// The latest release on GitHub, and only when it is newer than this build, the
/// version Homebrew has, within `RELEASE_CHECK_TIMEOUT` in all. `None` if GitHub
/// could not be asked.
pub fn check_update() -> Option<Update> {
    check_update_with(
        request(RELEASES_LATEST, RELEASE_CHECK_TIMEOUT - CHECK_MARGIN),
        |max_time| request(HOMEBREW_FORMULA, max_time),
        env!("CARGO_PKG_VERSION").trim_end_matches("-dev"),
    )
}

/// `check_update` with the requests given (tests run a shell instead of curl).
fn check_update_with(
    github: Command,
    homebrew: impl FnOnce(Duration) -> Command,
    current: &str,
) -> Option<Update> {
    let start = Instant::now();
    let github = fetch(github).and_then(|body| release_from_json(&body))?;
    let homebrew = if is_newer(&github, current) {
        homebrew_budget(start.elapsed())
            .and_then(|max_time| fetch(homebrew(max_time)))
            .and_then(|body| formula_version_from_json(&body))
    } else {
        None
    };
    Some(update_from(&github, homebrew.as_deref(), current))
}

/// How long the Homebrew request may take after the GitHub one took `elapsed`, or
/// `None` if too little is left.
fn homebrew_budget(elapsed: Duration) -> Option<Duration> {
    RELEASE_CHECK_TIMEOUT
        .checked_sub(elapsed)?
        .checked_sub(CHECK_MARGIN)
        .filter(|left| *left >= CHECK_MARGIN)
}

/// The update for the latest release `github`, given the version Homebrew has
/// (`None` if it could not be asked).
fn update_from(github: &str, homebrew: Option<&str>, current: &str) -> Update {
    if !is_newer(github, current) {
        return Update::UpToDate(github.to_string());
    }
    match homebrew {
        // What `brew upgrade` installs, whether behind or ahead of GitHub.
        Some(brew) if is_newer(brew, current) => Update::Available(brew.to_string()),
        Some(_) => Update::ComingToHomebrew(github.to_string()),
        None => Update::Available(github.to_string()),
    }
}

/// What a request prints, if it succeeds (tests run a shell instead of curl).
fn fetch(mut request: Command) -> Option<Vec<u8>> {
    let out = request.output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// The macOS curl (by path, so PATH cannot pick another one), without the user's
/// curlrc (`-q` works only as the first argument), https only (redirects too),
/// failing on an HTTP error, giving up after `max_time` (written with a `.`, so in the
/// C locale).
fn request(url: &str, max_time: Duration) -> Command {
    let mut cmd = Command::new("/usr/bin/curl");
    cmd.env("LC_ALL", "C")
        .args([
            "-q",
            "--silent",
            "--fail",
            "--location",
            "--proto",
            "=https",
        ])
        .arg("--max-time")
        .arg(format!("{:.3}", max_time.as_secs_f64()))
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

/// The stable version in a Homebrew formula JSON (`versions.stable`), only if it
/// starts with a digit (`is_newer` reads anything else as 0).
fn formula_version_from_json(body: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    let version = json.get("versions")?.get("stable")?.as_str()?;
    version
        .starts_with(|c: char| c.is_ascii_digit())
        .then(|| version.to_string())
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
    fn formula_version_from_json_needs_a_version_number() {
        let get = |s: &str| formula_version_from_json(s.as_bytes());
        assert_eq!(
            get(r#"{"versions":{"stable":"3.0.3","head":"HEAD","bottle":true}}"#).as_deref(),
            Some("3.0.3")
        );
        assert_eq!(get(r#"{"versions":{"head":"HEAD"}}"#), None);
        assert_eq!(get(r#"{"stable":"3.0.3"}"#), None);
        assert_eq!(get(r#"{"versions":{"stable":303}}"#), None);
        assert_eq!(get(r#"{"versions":{"stable":"HEAD"}}"#), None);
        assert_eq!(get(r#"{"versions":{"stable":""}}"#), None);
        assert_eq!(get("<html>not found</html>"), None);
        assert_eq!(get(""), None);
    }

    #[test]
    fn update_from_github_and_homebrew() {
        let up = |v: &str| Update::UpToDate(v.to_string());
        let available = |v: &str| Update::Available(v.to_string());
        let coming = |v: &str| Update::ComingToHomebrew(v.to_string());
        // GitHub has nothing newer: Homebrew does not matter.
        assert_eq!(update_from("3.0.3", None, "3.0.3"), up("3.0.3"));
        assert_eq!(update_from("3.0.3", Some("3.0.4"), "3.0.4"), up("3.0.3"));
        // Homebrew has it.
        assert_eq!(
            update_from("3.0.4", Some("3.0.4"), "3.0.3"),
            available("3.0.4")
        );
        // Homebrew has a newer version than this build, but not the latest yet.
        assert_eq!(
            update_from("3.0.5", Some("3.0.4"), "3.0.3"),
            available("3.0.4")
        );
        // Homebrew ahead of GitHub: what brew upgrade installs.
        assert_eq!(
            update_from("3.0.4", Some("3.0.5"), "3.0.3"),
            available("3.0.5")
        );
        // Homebrew does not have it yet.
        assert_eq!(
            update_from("3.0.4", Some("3.0.3"), "3.0.3"),
            coming("3.0.4")
        );
        assert_eq!(
            update_from("3.0.4", Some("3.0.2"), "3.0.3"),
            coming("3.0.4")
        );
        assert_eq!(
            update_from("3.0.0", Some("3.0.0-rc.1"), "3.0.0-rc.1"),
            coming("3.0.0")
        );
        // Homebrew could not be asked: as before.
        assert_eq!(update_from("3.0.4", None, "3.0.3"), available("3.0.4"));
    }

    #[test]
    fn homebrew_gets_what_is_left_of_the_check() {
        let ms = Duration::from_millis;
        assert_eq!(homebrew_budget(Duration::ZERO), Some(ms(4500)));
        assert_eq!(homebrew_budget(ms(3900)), Some(ms(600)));
        assert_eq!(homebrew_budget(ms(4000)), Some(ms(500)));
        assert_eq!(homebrew_budget(ms(4400)), None);
        assert_eq!(homebrew_budget(ms(4600)), None);
        assert_eq!(homebrew_budget(ms(5000)), None);
        assert_eq!(homebrew_budget(ms(6000)), None);
    }

    #[test]
    fn request_uses_the_system_curl_without_curlrc() {
        let cmd = request(RELEASES_LATEST, RELEASE_CHECK_TIMEOUT);
        assert_eq!(cmd.get_program(), "/usr/bin/curl");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args.first(), Some(&"-q"));
        let i = args.iter().position(|a| *a == "--max-time").unwrap();
        assert_eq!(args[i + 1], "5.000");
        assert_eq!(args.last(), Some(&RELEASES_LATEST));
        let cmd = request(HOMEBREW_FORMULA, Duration::from_millis(1234));
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args[i + 1], "1.234");
    }

    /// The real curl takes every option, a fractional time included: an http URL is
    /// then refused by `--proto` (exit 1, no network), while an unknown or badly
    /// used option exits with 2.
    #[test]
    fn curl_accepts_the_options() {
        for max_time in [RELEASE_CHECK_TIMEOUT, Duration::from_millis(1234)] {
            let out = request("http://127.0.0.1:9/", max_time).output().unwrap();
            assert_eq!(out.status.code(), Some(1), "{max_time:?}");
        }
    }

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn check_asks_homebrew_only_about_a_newer_release() {
        let github = || sh(r#"echo '{"tag_name":"v3.0.4"}'"#);
        let brew = |version: &'static str| {
            move |max_time: Duration| {
                assert!(max_time <= RELEASE_CHECK_TIMEOUT - CHECK_MARGIN);
                sh(&format!(
                    r#"echo '{{"versions":{{"stable":"{version}"}}}}'"#
                ))
            }
        };
        assert_eq!(
            check_update_with(github(), brew("3.0.3"), "3.0.3"),
            Some(Update::ComingToHomebrew("3.0.4".into()))
        );
        assert_eq!(
            check_update_with(github(), brew("3.0.4"), "3.0.3"),
            Some(Update::Available("3.0.4".into()))
        );
        // Homebrew does not answer: as before.
        assert_eq!(
            check_update_with(github(), |_| sh("exit 22"), "3.0.3"),
            Some(Update::Available("3.0.4".into()))
        );
        // Nothing newer: Homebrew is not asked.
        assert_eq!(
            check_update_with(github(), |_| -> Command { unreachable!() }, "3.0.4"),
            Some(Update::UpToDate("3.0.4".into()))
        );
        // GitHub does not answer: unknown, Homebrew is not asked.
        assert_eq!(
            check_update_with(sh("exit 22"), |_| -> Command { unreachable!() }, "3.0.3"),
            None
        );
    }

    #[test]
    fn body_only_from_a_request_that_succeeds() {
        let json = r#"echo '{"tag_name":"v9.0.0"}'"#;
        let body = fetch(sh(json)).unwrap();
        assert_eq!(release_from_json(&body).as_deref(), Some("9.0.0"));
        // curl --fail exits with 22 on an HTTP error, whatever it printed.
        assert_eq!(fetch(sh(&format!("{json}; exit 22"))), None);
        assert_eq!(fetch(Command::new("/nonexistent/curl")), None);
    }
}
