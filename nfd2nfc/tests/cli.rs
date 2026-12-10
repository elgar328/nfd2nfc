//! CLI tests: run the built `nfd2nfc` binary against a temporary home folder and
//! check the JSON it prints, which scripts and agents rely on.
//!
//! Only `config` and `convert` are run, and `log` with option values that the argument
//! parser rejects before anything runs. Without a command the binary starts the TUI,
//! which registers the real launchd service; `status`, `watcher` and `log` talk to
//! launchd, the network or the system log.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use nfd2nfc_core::normalizer::NormalizationTarget;
use nfd2nfc_core::protect::DEFAULT_PROTECT_PATTERNS;
use serde_json::Value;
use tempfile::TempDir;

/// A temporary home folder. Its canonical path is used, so paths print as `~/...`.
struct Home {
    _dir: TempDir,
    path: PathBuf,
}

impl Home {
    fn new() -> Home {
        // Not `.tmpXXXX`, which the default `.*` would protect.
        let dir = tempfile::Builder::new()
            .prefix("nfd2nfc-home-")
            .tempdir()
            .unwrap();
        let path = fs::canonicalize(dir.path()).unwrap();
        let home = Home { _dir: dir, path };
        // Before the tests write anything: the binary must take this folder as home.
        // A path inside it prints as `~/...` only then. This guards the tests' own
        // writes, not this first run: before any command the binary migrates an old
        // config in whatever home it uses.
        let probe = home.path.join("probe");
        let out = home.json(&["config", "check", probe.to_str().unwrap(), "--json"]);
        assert_eq!(out[0]["path"], "~/probe", "the binary does not use HOME");
        home
    }

    /// A config with only these protect patterns: the home lies under `/private`,
    /// which the defaults protect, so a conversion in it with Protect on would be
    /// refused.
    fn protect_only(&self, patterns: &[&str]) {
        let list: Vec<String> = patterns.iter().map(|p| format!("{p:?}")).collect();
        fs::create_dir_all(self.config_dir()).unwrap();
        fs::write(
            self.config_file(),
            format!("protect_patterns = [{}]\n", list.join(", ")),
        )
        .unwrap();
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    fn config_dir(&self) -> PathBuf {
        self.join(".config/nfd2nfc")
    }

    fn config_file(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }

    /// Run `nfd2nfc <args>` with this home.
    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.path, args)
    }

    /// Run `nfd2nfc <args>` with this home, from the folder `dir`.
    fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        assert!(
            matches!(args.first(), Some(&"config") | Some(&"convert")),
            "only config and convert commands are run here: {args:?}"
        );
        self.spawn(dir, args)
    }

    /// Run `nfd2nfc <args>` with this home, from the folder `dir`, without checking
    /// which command it is.
    fn spawn(&self, dir: &Path, args: &[&str]) -> Output {
        if let Ok(real) = std::env::var("HOME") {
            assert_ne!(Path::new(&real), self.path.as_path());
        }
        Command::new(env!("CARGO_BIN_EXE_nfd2nfc"))
            .args(args)
            .env("HOME", &self.path)
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// Run a command that must succeed and print JSON.
    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?} printed no JSON ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    /// Run a command that must fail but still print JSON (a conversion with errors).
    fn json_failing(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?} should fail");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?} printed no JSON ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    /// Run a command that must fail; returns its error output.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?} should fail");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// Run a command that clap must reject (exit status 2); returns its error output.
    /// `log` is allowed here too: the parser stops before it reads the system log.
    fn usage_error(&self, args: &[&str]) -> String {
        assert!(
            matches!(
                args.first(),
                Some(&"config") | Some(&"convert") | Some(&"log")
            ),
            "only config, convert and rejected log commands are run here: {args:?}"
        );
        let out = self.spawn(&self.path, args);
        assert_eq!(out.status.code(), Some(2), "{args:?} should be rejected");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

fn nfd(s: &str) -> String {
    NormalizationTarget::NFD.convert(s)
}

fn nfc(s: &str) -> String {
    NormalizationTarget::NFC.convert(s)
}

/// The keys of a JSON object, sorted.
fn keys(v: &Value) -> Vec<&str> {
    let mut k: Vec<&str> = v
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {v}"))
        .keys()
        .map(String::as_str)
        .collect();
    k.sort_unstable();
    k
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("not an array: {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

/// Names in `dir`, as stored.
fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

const ENTRY_KEYS: [&str; 5] = ["action", "index", "note", "path", "status"];
const PATTERN_KEYS: [&str; 4] = ["note", "pattern", "status", "type"];

#[test]
fn paths_add_list_remove() {
    let home = Home::new();
    fs::create_dir(home.join("w")).unwrap();

    let added = home.json(&["config", "add", "~/w", "--json"]);
    assert_eq!(keys(&added), ["added"]);
    assert_eq!(keys(&added["added"]), ENTRY_KEYS);
    assert_eq!(added["added"]["index"], 1);
    assert_eq!(added["added"]["path"], "~/w");
    assert_eq!(added["added"]["action"], "watch");
    assert_eq!(added["added"]["status"], "active");
    assert!(added["added"]["note"].is_null());

    let saved = fs::read_to_string(home.config_file()).unwrap();
    let preview = home.json(&[
        "config",
        "add",
        "~/w/ex",
        "--action",
        "exclude",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(keys(&preview), ["affected", "would_add"]);
    assert_eq!(keys(&preview["would_add"]), ENTRY_KEYS);
    assert_eq!(preview["would_add"]["path"], "~/w/ex");
    assert_eq!(preview["would_add"]["action"], "exclude");
    assert_eq!(preview["would_add"]["status"], "not_found");
    assert_eq!(preview["would_add"]["note"], "path does not exist");
    assert_eq!(preview["affected"], Value::Array(Vec::new()));
    assert_eq!(fs::read_to_string(home.config_file()).unwrap(), saved);

    let list = home.json(&["config", "list", "--json"]);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0], added["added"]);

    let preview = home.json(&["config", "remove", "1", "--dry-run", "--json"]);
    assert_eq!(keys(&preview), ["affected", "would_remove"]);
    assert_eq!(preview["would_remove"], added["added"]);
    assert_eq!(fs::read_to_string(home.config_file()).unwrap(), saved);

    let removed = home.json(&["config", "remove", "1", "--json"]);
    assert_eq!(keys(&removed), ["removed"]);
    assert_eq!(removed["removed"], added["added"]);
    assert_eq!(
        home.json(&["config", "list", "--json"]),
        Value::Array(Vec::new())
    );
}

/// Dry runs number existing entries as `config list` does now (the numbers `config
/// remove` takes), not as they would be after the change.
#[test]
fn dry_run_numbers_entries_as_listed_now() {
    let home = Home::new();
    fs::create_dir_all(home.join("a/b/c/d")).unwrap();
    home.json(&["config", "add", "~/a/b", "--json"]);
    home.json(&["config", "add", "~/a/b/c", "--json"]);

    let preview = home.json(&["config", "add", "~/a", "--dry-run", "--json"]);
    assert_eq!(preview["would_add"]["index"], 1);
    assert!(preview["would_add"]["note"].is_null());
    assert_eq!(
        preview["affected"],
        serde_json::json!([
            {"index": 1, "path": "~/a/b", "action": "watch", "status": "redundant",
             "note": "covered by the new entry: ~/a"},
            {"index": 2, "path": "~/a/b/c", "action": "watch", "status": "redundant",
             "note": "covered by the new entry: ~/a"},
        ])
    );
    let out = home.run(&["config", "add", "~/a", "--dry-run"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("    #1: ~/a/b → redundant (covered by the new entry: ~/a)\n"),
        "{text}"
    );

    let preview = home.json(&["config", "remove", "1", "--dry-run", "--json"]);
    assert_eq!(
        preview["affected"],
        serde_json::json!([
            {"index": 2, "path": "~/a/b/c", "action": "watch", "status": "active", "note": null},
        ])
    );
    let out = home.run(&["config", "remove", "1", "--dry-run"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("    #2: ~/a/b/c → active\n"), "{text}");

    // A new entry covered by an existing one names it by its current number.
    let preview = home.json(&["config", "add", "~/a/b/c/d", "--dry-run", "--json"]);
    assert_eq!(preview["would_add"]["note"], "covered by #1: ~/a/b");
}

/// Two entries with the same path text (a hand-edited file) are told apart in dry
/// runs by their position, not matched by text.
#[test]
fn dry_run_with_entries_of_the_same_path() {
    let home = Home::new();
    fs::create_dir_all(home.config_dir()).unwrap();
    fs::create_dir(home.join("w")).unwrap();
    fs::write(
        home.config_file(),
        "config_version = 3\n\n[[paths]]\npath = \"~/w\"\naction = \"watch\"\n\n\
         [[paths]]\npath = \"~/w\"\naction = \"exclude\"\n",
    )
    .unwrap();
    let list = home.json(&["config", "list", "--json"]);
    assert_eq!(list[1]["status"], "duplicate");

    // Without the watch entry, the exclude entry (#2) is no longer a duplicate.
    let preview = home.json(&["config", "remove", "1", "--dry-run", "--json"]);
    assert_eq!(
        preview["affected"],
        serde_json::json!([
            {"index": 2, "path": "~/w", "action": "exclude", "status": "active", "note": null},
        ])
    );
    let out = home.run(&["config", "remove", "1", "--dry-run"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("    #2: ~/w → active\n"), "{text}");

    // Removing the duplicate changes nothing else.
    let preview = home.json(&["config", "remove", "2", "--dry-run", "--json"]);
    assert_eq!(preview["affected"], serde_json::json!([]));

    // A new entry covering both: only the watch entry (#1) changes; the duplicate
    // still refers to #1.
    let preview = home.json(&["config", "add", "~", "--dry-run", "--json"]);
    assert_eq!(preview["would_add"]["index"], 1);
    assert_eq!(
        preview["affected"],
        serde_json::json!([
            {"index": 1, "path": "~/w", "action": "watch", "status": "redundant",
             "note": "covered by the new entry: ~"},
        ])
    );
}

/// `config add` says when the entry it added is not simply active.
#[test]
fn added_entry_status_is_shown() {
    let home = Home::new();
    fs::create_dir(home.join("w")).unwrap();
    let out = home.run(&["config", "add", "~/nope"]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Added: ~/nope (watch)\n  → Status: not_found (path does not exist)\n"
    );
    let out = home.run(&["config", "add", "~/w"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Added: ~/w (watch)\n");
    fs::create_dir(home.join("w/x")).unwrap();
    let out = home.run(&["config", "add", "~/w/x"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Added: ~/w/x (watch)\n  → Status: redundant (covered by #2: ~/w)\n"
    );
}

#[test]
fn relative_paths_are_stored_absolute() {
    let home = Home::new();
    let w = home.join("w");
    fs::create_dir_all(w.join("x")).unwrap();

    let out = home.run_in(&w, &["config", "add", ".", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let added: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(added["added"]["path"], "~/w");
    assert_eq!(added["added"]["status"], "active");

    let out = home.run_in(
        &w,
        &["config", "add", "./x", "--action", "exclude", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let added: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(added["added"]["path"], "~/w/x");

    // Read back from another folder: still the same entries.
    let list = home.json(&["config", "list", "--json"]);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["path"], "~/w");
    assert_eq!(list[0]["status"], "active");
    assert_eq!(list[1]["path"], "~/w/x");
    assert_eq!(list[1]["status"], "active");

    let err = home.fails(&["config", "add", ""]);
    assert!(err.contains("The path is empty"), "{err}");
}

/// `config add` stores paths without `.`, `..` and a trailing `/`, except where a
/// `..` follows a symlink (it then leads elsewhere than the text says).
#[test]
fn added_paths_are_normalized() {
    let home = Home::new();
    fs::create_dir_all(home.join("v/sub")).unwrap();
    fs::create_dir(home.join("u")).unwrap();
    fs::create_dir_all(home.join("real/inner")).unwrap();
    std::os::unix::fs::symlink(home.join("real/inner"), home.join("link")).unwrap();

    let out = home.run_in(&home.join("v/sub"), &["config", "add", "..", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let added: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(added["added"]["path"], "~/v");
    // Still the same folder once the one it was added from is gone.
    fs::remove_dir(home.join("v/sub")).unwrap();
    let list = home.json(&["config", "list", "--json"]);
    assert_eq!(list[0]["path"], "~/v");
    assert_eq!(list[0]["status"], "active");

    home.json(&["config", "add", "~/u/", "--json"]);
    let saved = fs::read_to_string(home.config_file()).unwrap();
    let u = home.join("u");
    assert!(
        saved.contains(&format!("path = \"{}\"\n", u.display())),
        "{saved}"
    );

    // `~/link/..` is `~/real`, not `~`: kept as typed.
    let added = home.json(&["config", "add", "~/link/..", "--json"]);
    assert_eq!(added["added"]["path"], "~/link/..");
    assert_eq!(added["added"]["status"], "active");
    let err = home.fails(&["config", "add", "~/real"]);
    assert!(err.contains("Path already configured"), "{err}");

    // Extra slashes after `~` stay inside the home folder.
    let added = home.json(&["config", "add", "~//w", "--dry-run", "--json"]);
    assert_eq!(added["would_add"]["path"], "~/w");
    let err = home.fails(&["config", "add", "~//u"]);
    assert!(err.contains("Path already configured as #2: ~/u"), "{err}");
    let checked = home.json(&["config", "check", "~//probe", "--json"]);
    assert_eq!(checked[0]["path"], "~/probe");
}

#[test]
fn protect_patterns() {
    let home = Home::new();

    // No config file: the defaults.
    let list = home.json(&["config", "protect", "list", "--json"]);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), DEFAULT_PROTECT_PATTERNS.len());
    for p in list {
        assert_eq!(keys(p), PATTERN_KEYS);
        let kind = p["type"].as_str().unwrap();
        assert!(kind == "path" || kind == "name", "{p}");
    }
    assert!(list.iter().any(|p| p["pattern"] == "*.app"));

    let added = home.json(&["config", "protect", "add", "*.foo", "--json"]);
    assert_eq!(keys(&added), ["added"]);
    assert_eq!(keys(&added["added"]), PATTERN_KEYS);
    assert_eq!(added["added"]["pattern"], "*.foo");
    assert_eq!(added["added"]["type"], "name");
    assert_eq!(added["added"]["status"], "active");
    assert!(added["added"]["note"].is_null());

    let missing = home.json(&["config", "protect", "add", "~/nope", "--json"]);
    assert_eq!(missing["added"]["type"], "path");
    assert_eq!(missing["added"]["status"], "not_found");
    assert_eq!(
        missing["added"]["note"],
        "path does not exist; protected if it is created later"
    );

    let err = home.fails(&["config", "protect", "add", "*.foo", "--json"]);
    assert!(err.contains("Pattern already exists"), "{err}");

    let removed = home.json(&["config", "protect", "remove", "*.foo", "--json"]);
    assert_eq!(keys(&removed), ["removed"]);
    assert_eq!(removed["removed"].as_array().unwrap().len(), 1);
    assert_eq!(removed["removed"][0]["pattern"], "*.foo");

    let preview = home.json(&["config", "protect", "reset", "--dry-run", "--json"]);
    assert_eq!(keys(&preview), ["would_set"]);
    assert_eq!(
        preview["would_set"].as_array().unwrap().len(),
        DEFAULT_PROTECT_PATTERNS.len()
    );
    let list = home.json(&["config", "protect", "list", "--json"]);
    assert_eq!(
        list.as_array().unwrap().len(),
        DEFAULT_PROTECT_PATTERNS.len() + 1
    );

    let reset = home.json(&["config", "protect", "reset", "--json"]);
    assert_eq!(keys(&reset), ["patterns"]);
    assert_eq!(
        reset["patterns"].as_array().unwrap().len(),
        DEFAULT_PROTECT_PATTERNS.len()
    );
    let list = home.json(&["config", "protect", "list", "--json"]);
    assert_eq!(list, reset["patterns"]);

    // A path that leads to the root folder is refused like "/".
    for pattern in ["/", "/Users/.."] {
        let err = home.fails(&["config", "protect", "add", pattern, "--json"]);
        assert!(err.contains("Cannot protect the root folder"), "{err}");
    }
    assert_eq!(home.json(&["config", "protect", "list", "--json"]), list);
    // Written into the file by hand: listed as invalid, without a type.
    fs::write(
        home.config_file(),
        "config_version = 3\nprotect_patterns = [\"/Users/..\", \"/\"]\n",
    )
    .unwrap();
    let list = home.json(&["config", "protect", "list", "--json"]);
    for p in list.as_array().unwrap() {
        assert_eq!(p["status"], "invalid", "{p}");
        assert!(p["type"].is_null(), "{p}");
        assert_eq!(p["note"], "Cannot protect the root folder", "{p}");
    }
}

#[test]
fn watch_path_on_a_volume_inside_another() {
    let home = Home::new();
    home.json(&["config", "add", "/", "--json"]);
    // `/dev` is a separate file system: its own entry, not covered by `/`.
    let preview = home.json(&["config", "add", "/dev", "--dry-run", "--json"]);
    assert_eq!(
        preview["would_add"]["note"],
        "on another volume inside #1: /"
    );
    let added = home.json(&["config", "add", "/dev", "--json"]);
    assert_eq!(added["added"]["status"], "active");
    assert_eq!(added["added"]["note"], "on another volume inside #1: /");
    // Without `/`, the note goes: that counts as a change.
    let preview = home.json(&["config", "remove", "1", "--dry-run", "--json"]);
    assert_eq!(preview["affected"][0]["index"], 2);
    assert_eq!(preview["affected"][0]["path"], "/dev");
    assert!(preview["affected"][0]["note"].is_null());

    home.json(&["config", "remove", "2", "--json"]);
    let checks = home.json(&["config", "check", "/dev/null", "/bin/ls", "--json"]);
    assert_eq!(checks[0]["decision"], "other_volume");
    assert_eq!(checks[0]["entry_index"], 1);
    assert_eq!(checks[0]["entry_path"], "/");
    assert_eq!(checks[1]["decision"], "convert");
    let out = home.run(&["config", "check", "/dev/null"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("on a different volume from #1"), "{text}");
    assert!(text.contains("add a folder on that volume"), "{text}");
}

#[test]
fn config_check_decisions() {
    let home = Home::new();
    fs::create_dir_all(home.join("w/ex")).unwrap();
    fs::write(home.join("w").join(nfd("한글.txt")), "").unwrap();
    home.json(&["config", "add", "~/w", "--json"]);
    home.json(&["config", "add", "~/w/ex", "--action", "exclude", "--json"]);

    let checks = home.json(&[
        "config",
        "check",
        // Typed in NFC; judged by the stored (NFD) name.
        &format!("~/w/{}", nfc("한글.txt")),
        "~/w/X.app",
        "~/w/ex/y",
        "~/other",
        home.path.to_str().unwrap(),
        "--json",
    ]);
    let checks = checks.as_array().unwrap();
    assert_eq!(checks.len(), 5);
    for c in checks {
        assert_eq!(
            keys(c),
            [
                "decision",
                "entry_index",
                "entry_path",
                "nfd",
                "path",
                "pattern"
            ]
        );
    }

    let stored = &checks[0];
    assert_eq!(stored["path"], format!("~/w/{}", nfd("한글.txt")));
    assert_eq!(stored["decision"], "convert");
    assert_eq!(stored["nfd"], true);
    assert_eq!(stored["entry_index"], 1);
    assert_eq!(stored["entry_path"], "~/w");
    assert!(stored["pattern"].is_null());

    let app = &checks[1];
    assert_eq!(app["path"], "~/w/X.app");
    assert_eq!(app["decision"], "protected");
    assert_eq!(app["pattern"], "*.app");
    assert_eq!(app["entry_path"], "~/w");
    assert_eq!(app["nfd"], false);

    let excluded = &checks[2];
    assert_eq!(excluded["decision"], "excluded");
    assert_eq!(excluded["entry_index"], 2);
    assert_eq!(excluded["entry_path"], "~/w/ex");

    let other = &checks[3];
    assert_eq!(other["path"], "~/other");
    assert_eq!(other["decision"], "not_watched");
    assert!(other["entry_index"].is_null());
    assert!(other["entry_path"].is_null());
    assert!(other["pattern"].is_null());

    // The home folder holds a watch folder: never renamed.
    let parent = &checks[4];
    assert_eq!(parent["decision"], "contains_entry_path");
    assert_eq!(parent["entry_index"], 1);
}

#[test]
fn convert_dry_run_matches_conversion() {
    let home = Home::new();
    home.protect_only(&[".*"]);
    let w = home.join("w");
    fs::create_dir_all(w.join(".hid")).unwrap();
    fs::write(w.join(nfd("한글.txt")), "").unwrap();
    fs::create_dir(w.join(nfd("폴더"))).unwrap();
    fs::write(w.join(".hid").join(nfd("숨김.txt")), "").unwrap();
    let before = names_in(&w);

    let dry_keys = [
        "count",
        "errors",
        "not_downloaded",
        "skipped",
        "target",
        "would_convert",
    ];
    let run_keys = [
        "converted",
        "count",
        "errors",
        "not_downloaded",
        "skipped",
        "target",
    ];

    // Without protection the hidden folder's file is included.
    let unprotected = home.json(&[
        "convert",
        "~/w",
        "--mode",
        "recursive",
        "--no-protect",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(unprotected["count"], 3);
    assert_eq!(unprotected["skipped"], Value::Array(Vec::new()));

    let preview = home.json(&[
        "convert",
        "~/w",
        "--mode",
        "recursive",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(keys(&preview), dry_keys);
    assert_eq!(preview["target"], "nfc");
    assert_eq!(preview["count"], 2);
    assert_eq!(strings(&preview["skipped"]), ["~/w/.hid"]);
    assert_eq!(preview["errors"], Value::Array(Vec::new()));
    assert_eq!(preview["not_downloaded"], Value::Array(Vec::new()));
    let mut expected: Vec<String> = strings(&preview["would_convert"])
        .iter()
        .map(|p| nfc(p))
        .collect();
    expected.sort();
    assert_eq!(names_in(&w), before);

    let done = home.json(&["convert", "~/w", "--mode", "recursive", "--json"]);
    assert_eq!(keys(&done), run_keys);
    assert_eq!(done["count"], 2);
    assert_eq!(strings(&done["skipped"]), ["~/w/.hid"]);
    // The preview lists names as they were, the result as they are now.
    let mut converted = strings(&done["converted"]);
    converted.sort();
    assert_eq!(converted, expected);
    assert!(names_in(&w).iter().all(|n| *n == nfc(n)));
    assert_eq!(names_in(&w.join(".hid")), [nfd("숨김.txt")]);

    let again = home.json(&[
        "convert",
        "~/w",
        "--mode",
        "recursive",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(again["count"], 0);
    let out = home.run(&["convert", "~/w", "--mode", "recursive", "--dry-run"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("Nothing to convert.\n"), "{stdout}");
    fs::create_dir(home.join("empty")).unwrap();
    let out = home.run(&["convert", "~/empty", "--mode", "recursive"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Nothing to convert.\n"
    );
}

/// Characters NFC would replace on their own (U+FA19, a CJK compatibility
/// ideograph; U+212B, the Angstrom sign) are never changed: a name with nothing
/// else to compose is left alone, and another keeps them while its decomposed
/// parts are composed.
#[test]
fn convert_keeps_compatibility_ideographs() {
    let home = Home::new();
    let w = home.join("w");
    fs::create_dir_all(&w).unwrap();
    let only = "\u{FA19}社.txt";
    fs::write(w.join(only), "").unwrap();
    fs::write(w.join("\u{212B}.txt"), "").unwrap();
    let args = ["convert", "~/w", "--mode", "recursive", "--no-protect"];
    let out = home.run(&[&args[..], &["--dry-run"]].concat());
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("Nothing to convert.\n"), "{stdout}");

    fs::write(w.join(format!("{}\u{FA19}.txt", nfd("한글"))), "").unwrap();
    let preview = home.json(&[&args[..], &["--dry-run", "--json"]].concat());
    assert_eq!(preview["count"], 1);
    let done = home.json(&[&args[..], &["--json"]].concat());
    assert_eq!(done["count"], 1);
    assert_eq!(
        strings(&done["converted"]),
        ["~/w/한글\u{FA19}.txt".to_string()]
    );
    let mut expected = vec![
        only.to_string(),
        "\u{212B}.txt".to_string(),
        "한글\u{FA19}.txt".to_string(),
    ];
    expected.sort();
    assert_eq!(names_in(&w), expected);

    // `config check` does not take such a name for one to convert.
    home.json(&["config", "add", "~/w", "--json"]);
    let checks = home.json(&["config", "check", &format!("~/w/{only}"), "--json"]);
    assert_eq!(checks[0]["decision"], "convert");
    assert_eq!(checks[0]["nfd"], false);
}

/// A path that cannot be reached is reported as such, not as missing; a file where a
/// folder was expected on the way is missing.
#[test]
fn convert_inaccessible_path() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let locked = home.join("locked");
    fs::create_dir_all(locked.join("inner")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let errors: Vec<String> = ["name", "top_level", "recursive"]
        .iter()
        .map(|mode| {
            let out = home.run(&["convert", "~/locked/inner", "--mode", mode, "--dry-run"]);
            assert_eq!(out.status.code(), Some(1), "{mode}");
            String::from_utf8_lossy(&out.stderr).into_owned()
        })
        .collect();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    for err in errors {
        assert!(
            err.contains("Cannot access ~/locked/inner: Permission denied"),
            "{err}"
        );
        assert!(!err.contains("does not exist"), "{err}");
    }

    fs::write(home.join("f"), "").unwrap();
    for mode in ["name", "recursive"] {
        let err = home.fails(&["convert", "~/f/x", "--mode", mode]);
        assert!(err.contains("Path does not exist: ~/f/x"), "{err}");
    }
}

/// Folder modes refuse a file and point at Name mode, also in dry runs.
#[test]
fn convert_folder_mode_on_a_file() {
    let home = Home::new();
    fs::write(home.join(&nfd("파일.txt")), "").unwrap();
    let typed = format!("~/{}", nfd("파일.txt"));
    for mode in ["top_level", "recursive"] {
        for dry_run in [false, true] {
            let mut args = vec!["convert", typed.as_str(), "--mode", mode];
            if dry_run {
                args.push("--dry-run");
            }
            let err = home.fails(&args);
            assert!(
                err.contains(&format!("Not a directory: {typed}; use --mode name")),
                "{args:?}: {err}"
            );
        }
    }
    // The file is left as it was.
    assert!(home.join(&nfd("파일.txt")).exists());
}

/// With protection on, a conversion needs the user's protect patterns: a config that
/// cannot be read is refused (dry runs and Name mode too), not replaced by the
/// defaults. `--no-protect` does not read the patterns.
#[test]
fn convert_refuses_unreadable_config_with_protect() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let w = home.join("w");
    fs::create_dir_all(w.join(".hid")).unwrap();
    fs::write(w.join(nfd("한글.txt")), "").unwrap();
    fs::write(w.join(".hid").join(nfd("숨김.txt")), "").unwrap();
    fs::create_dir_all(home.config_dir()).unwrap();
    let before = names_in(&w);

    let refused = |text: &str, hint: &str| {
        fs::write(home.config_file(), text).unwrap();
        for args in [
            &["convert", "~/w", "--mode", "recursive"][..],
            &[
                "convert",
                "~/w",
                "--mode",
                "top_level",
                "--dry-run",
                "--json",
            ],
        ] {
            let out = home.run(args);
            assert_eq!(out.status.code(), Some(1), "{args:?}");
            assert!(out.stdout.is_empty(), "{args:?}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains(&format!("{hint}, or use --no-protect")),
                "{args:?}: {err}"
            );
        }
        assert_eq!(fs::read_to_string(home.config_file()).unwrap(), text);
    };
    refused("garbage = [", "Fix ~/.config/nfd2nfc/config.toml");
    let err = home.fails(&["convert", "~/w", "--mode", "recursive"]);
    assert!(
        err.starts_with("Error: Config file format is invalid (Parse error"),
        "{err}"
    );
    refused("config_version = 99\n", "Upgrade nfd2nfc");

    // A file that cannot be read at all.
    fs::write(home.config_file(), "config_version = 3\n").unwrap();
    fs::set_permissions(home.config_file(), fs::Permissions::from_mode(0o000)).unwrap();
    let out = home.run(&["convert", "~/w", "--mode", "recursive", "--dry-run"]);
    fs::set_permissions(home.config_file(), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("Failed to read config file") && err.contains("or use --no-protect"),
        "{err}"
    );
    assert_eq!(names_in(&w), before);

    fs::write(home.config_file(), "garbage = [").unwrap();
    let unprotected = home.json(&[
        "convert",
        "~/w",
        "--mode",
        "recursive",
        "--no-protect",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(unprotected["count"], 2);
    let one = format!("~/w/{}", nfd("한글.txt"));
    let out = home.run(&["convert", &one, "--dry-run", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("or use --no-protect"), "{err}");
    let name = home.json(&["convert", &one, "--no-protect", "--dry-run", "--json"]);
    assert_eq!(name["count"], 1);
    assert_eq!(names_in(&w), before);
}

#[test]
fn convert_errors_exit_with_1() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    home.protect_only(&[".*"]);
    let w = home.join("w");
    let ro = w.join("ro");
    fs::create_dir_all(&ro).unwrap();
    fs::write(w.join(nfd("한글.txt")), "").unwrap();
    fs::write(ro.join(nfd("잠김.txt")), "").unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();

    // The dry run cannot tell that the folder refuses renames.
    let preview = home.json(&[
        "convert",
        "~/w",
        "--mode",
        "recursive",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(preview["count"], 2);
    let out = home.run(&["convert", "~/w", "--mode", "recursive", "--dry-run"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Would convert to NFC:"), "{stdout}");
    assert!(
        stdout.contains("2 would be converted, 0 errors"),
        "{stdout}"
    );

    let done = home.json_failing(&["convert", "~/w", "--mode", "recursive", "--json"]);
    assert_eq!(done["count"], 1);
    assert_eq!(done["errors"].as_array().unwrap().len(), 1);
    assert_eq!(
        done["errors"][0]["path"],
        format!("~/w/ro/{}", nfd("잠김.txt"))
    );

    let out = home.run(&["convert", "~/w", "--mode", "recursive"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("0 converted, 1 error\n"), "{stdout}");
    assert!(
        stderr.contains("Error: 1 item could not be converted"),
        "{stderr}"
    );

    // Name mode reports the failure in its JSON and text too, like a folder item:
    // the path once, then the reason.
    let one = format!("~/w/ro/{}", nfd("잠김.txt"));
    let done = home.json_failing(&["convert", &one, "--json"]);
    assert_eq!(done["count"], 0);
    assert_eq!(done["errors"][0]["path"], one);
    let error = done["errors"][0]["error"].as_str().unwrap();
    assert!(error.starts_with("Permission denied"), "{error}");

    let out = home.run(&["convert", &one]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("0 converted, 1 error\n"), "{stdout}");
    assert!(
        stderr.contains(&format!("Error: {one} — Permission denied")),
        "{stderr}"
    );
    assert!(!stderr.contains("Failed to rename"), "{stderr}");

    fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn convert_dangling_symlink_name_mode() {
    let home = Home::new();
    home.protect_only(&[".*"]);
    let w = home.join("w");
    fs::create_dir_all(&w).unwrap();
    let link = format!("~/w/{}", nfd("링크"));
    std::os::unix::fs::symlink("missing", w.join(nfd("링크"))).unwrap();

    let preview = home.json(&["convert", &link, "--dry-run", "--json"]);
    assert_eq!(preview["count"], 1);

    let done = home.json(&["convert", &link, "--json"]);
    assert_eq!(done["count"], 1);
    let names: Vec<String> = fs::read_dir(&w)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["링크"]);
    assert_eq!(fs::read_link(w.join("링크")).unwrap(), Path::new("missing"));

    // With a trailing slash the path means the link's target, which is missing.
    let err = home.fails(&["convert", &format!("~/w/{}/", "링크")]);
    assert!(err.contains("Path does not exist"), "{err}");
}

#[test]
fn convert_name_mode() {
    let home = Home::new();
    home.protect_only(&[".*"]);
    fs::write(home.path.join(nfd("파일.txt")), "").unwrap();
    let typed = format!("~/{}", nfc("파일.txt"));

    // A dry run lists the item by its real path and stored name, as a conversion
    // and folder modes do, not as typed (here relative, in NFC).
    fs::create_dir(home.join("sub")).unwrap();
    let relative = format!("../{}", nfc("파일.txt"));
    let out = home.run_in(
        &home.join("sub"),
        &["convert", &relative, "--dry-run", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let preview: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        keys(&preview),
        [
            "count",
            "errors",
            "not_downloaded",
            "skipped",
            "target",
            "would_convert"
        ]
    );
    assert_eq!(
        strings(&preview["would_convert"]),
        [format!("~/{}", nfd("파일.txt"))]
    );

    let done = home.json(&["convert", &typed, "--json"]);
    assert_eq!(
        keys(&done),
        [
            "converted",
            "count",
            "errors",
            "not_downloaded",
            "skipped",
            "target"
        ]
    );
    assert_eq!(done["count"], 1);
    assert_eq!(strings(&done["converted"]), [typed.as_str()]);
    assert!(names_in(&home.path).contains(&nfc("파일.txt")));

    let again = home.json(&["convert", &typed, "--json"]);
    assert_eq!(again["count"], 0);

    let back = home.json(&["convert", &typed, "--target", "nfd", "--json"]);
    assert_eq!(back["target"], "nfd");
    assert_eq!(back["count"], 1);
    assert!(names_in(&home.path).contains(&nfd("파일.txt")));
}

/// With protection on, a target that is protected or lies inside a protected
/// location is refused (dry runs and JSON too), judged from the watch folder that
/// contains it; `--no-protect` converts it.
#[test]
fn convert_refuses_a_protected_target() {
    let home = Home::new();
    home.protect_only(&["*.app"]);
    let app = home.join("w/Foo.app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join(nfd("한글.txt")), "").unwrap();
    let before = names_in(&app);
    let refused = |args: &[&str], expected: &str| {
        let out = home.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(err, format!("Error: {expected}\n"), "{args:?}");
    };
    let folder_refusal = "~/w/Foo.app is protected by \"*.app\"; use --no-protect to convert it";
    refused(
        &["convert", "~/w/Foo.app", "--mode", "recursive"],
        folder_refusal,
    );
    refused(
        &["convert", "~/w/Foo.app", "--mode", "top_level", "--dry-run"],
        folder_refusal,
    );
    refused(
        &["convert", "~/w/Foo.app", "--mode", "recursive", "--json"],
        folder_refusal,
    );
    let one = format!("~/w/Foo.app/{}", nfd("한글.txt"));
    refused(
        &["convert", &one, "--dry-run"],
        &format!(
            "{one} is inside a location protected by \"*.app\"; use --no-protect to convert it"
        ),
    );
    assert_eq!(names_in(&app), before);

    // Below the target, protected items are skipped as before.
    let out = home.json(&["convert", "~/w", "--mode", "recursive", "--json"]);
    assert_eq!(out["count"], 0);
    assert_eq!(strings(&out["skipped"]), ["~/w/Foo.app"]);

    // Inside a watch folder, judged from it, as the watcher judges it.
    fs::write(
        home.config_file(),
        format!(
            "protect_patterns = [\"*.app\"]\n[[paths]]\npath = {:?}\naction = \"watch\"\n",
            app.to_str().unwrap()
        ),
    )
    .unwrap();
    let out = home.json(&["convert", "~/w/Foo.app", "--mode", "recursive", "--json"]);
    assert_eq!(out["count"], 1);

    home.protect_only(&["*.app"]);
    fs::write(app.join(nfd("둘.txt")), "").unwrap();
    let out = home.json(&[
        "convert",
        "~/w/Foo.app",
        "--mode",
        "top_level",
        "--no-protect",
        "--json",
    ]);
    assert_eq!(out["count"], 1);
    assert!(
        names_in(&app).iter().all(|n| *n == nfc(n)),
        "{:?}",
        names_in(&app)
    );
}

/// A `watch_top_level` folder inside a protected location re-includes only the
/// items directly in it, as the watcher does: deeper targets and a recursive
/// conversion of it stay protected.
#[test]
fn convert_judges_a_top_level_watch_folder_by_its_own_items() {
    let home = Home::new();
    let app = home.join("w/Foo.app");
    let sub = app.join("Sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(app.join(nfd("바로.txt")), "").unwrap();
    fs::write(sub.join(nfd("깊이.txt")), "").unwrap();
    fs::create_dir_all(home.config_dir()).unwrap();
    fs::write(
        home.config_file(),
        format!(
            "protect_patterns = [\"*.app\"]\n[[paths]]\npath = {:?}\naction = \"watch_top_level\"\n",
            app.to_str().unwrap()
        ),
    )
    .unwrap();
    let refused = |args: &[&str], expected: &str| {
        let out = home.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(err, format!("Error: {expected}\n"), "{args:?}");
    };
    refused(
        &["convert", "~/w/Foo.app", "--mode", "recursive", "--dry-run"],
        "~/w/Foo.app is protected by \"*.app\"; use --no-protect to convert it",
    );
    let inside = |path: &str| {
        format!(
            "{path} is inside a location protected by \"*.app\"; use --no-protect to convert it"
        )
    };
    let deep = format!("~/w/Foo.app/Sub/{}", nfd("깊이.txt"));
    refused(&["convert", &deep], &inside(&deep));
    refused(
        &["convert", "~/w/Foo.app/Sub", "--mode", "top_level"],
        &inside("~/w/Foo.app/Sub"),
    );

    let out = home.json(&["convert", "~/w/Foo.app", "--mode", "top_level", "--json"]);
    assert_eq!(out["count"], 1);
    assert!(names_in(&app).contains(&nfc("바로.txt")));
    assert!(names_in(&sub).contains(&nfd("깊이.txt")));
    let direct = format!("~/w/Foo.app/{}", nfc("바로.txt"));
    let out = home.json(&["convert", &direct, "--target", "nfd", "--json"]);
    assert_eq!(out["count"], 1);
}

#[test]
fn migrates_a_v2_config() {
    let home = Home::new();
    fs::create_dir_all(home.config_dir()).unwrap();
    fs::create_dir(home.join("a")).unwrap();
    fs::create_dir(home.join("b")).unwrap();
    fs::write(
        home.config_file(),
        "[[paths]]\npath = \"~/a\"\naction = \"watch\"\nmode = \"recursive\"\n\n\
         [[paths]]\npath = \"~/b\"\naction = \"ignore\"\nmode = \"recursive\"\n",
    )
    .unwrap();

    let out = home.run(&["config", "list", "--json"]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Migrated config from version 2 to 3"),
        "{stderr}"
    );
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    let actions: Vec<(&str, &str)> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["path"].as_str().unwrap(), e["action"].as_str().unwrap()))
        .collect();
    assert_eq!(actions, [("~/a", "watch"), ("~/b", "exclude")]);
    assert!(home.config_dir().join("config.toml.v2.bak").exists());
    assert!(
        fs::read_to_string(home.config_file())
            .unwrap()
            .starts_with("config_version = 3\n")
    );

    // Done once.
    let out = home.run(&["config", "list", "--json"]);
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn refuses_to_change_a_broken_config() {
    let home = Home::new();
    fs::create_dir_all(home.config_dir()).unwrap();
    fs::create_dir(home.join("a")).unwrap();
    fs::write(home.config_file(), "garbage = [").unwrap();

    let err = home.fails(&["config", "add", "~/a", "--json"]);
    assert!(
        err.contains("Fix ~/.config/nfd2nfc/config.toml before changing it."),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(home.config_file()).unwrap(),
        "garbage = ["
    );

    let err = home.usage_error(&["config", "add", "~/a", "--action", "bogus"]);
    assert!(err.contains("invalid value 'bogus'"), "{err}");

    // `config check` cannot tell what the watcher does (it keeps an earlier config).
    let err = home.fails(&["config", "check", "~/a", "--json"]);
    assert!(
        err.contains("Config file format is invalid")
            && err.contains("Fix ~/.config/nfd2nfc/config.toml first."),
        "{err}"
    );
}

/// A config file from a newer version is read for listing (with a warning) but never
/// changed.
#[test]
fn refuses_to_change_a_newer_config() {
    let home = Home::new();
    fs::create_dir_all(home.config_dir()).unwrap();
    fs::create_dir(home.join("a")).unwrap();
    let newer = "config_version = 99\n";
    fs::write(home.config_file(), newer).unwrap();

    for args in [
        &["config", "add", "~/a"][..],
        &["config", "remove", "1"],
        &["config", "protect", "add", "*.foo"],
        &["config", "protect", "reset"],
    ] {
        let err = home.fails(args);
        assert!(
            err.contains("written by a newer version of nfd2nfc")
                && err.contains("Upgrade nfd2nfc to change it."),
            "{args:?}: {err}"
        );
    }
    assert_eq!(fs::read_to_string(home.config_file()).unwrap(), newer);

    // The file is fine for the newer version: `config check` asks for an upgrade.
    let err = home.fails(&["config", "check", "~/a", "--json"]);
    assert!(
        err.contains("written by a newer version of nfd2nfc")
            && err.contains("Upgrade nfd2nfc first.")
            && !err.contains("Fix "),
        "{err}"
    );

    let out = home.run(&["config", "list"]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("Warning: Config file was written by a newer version"),
        "{stderr}"
    );
}

/// Option values are checked by clap: exit status 2 and the possible values; mode
/// and target names are taken in any case.
#[test]
fn invalid_option_values() {
    let home = Home::new();
    fs::create_dir(home.join("w")).unwrap();
    for (option, value) in [("--mode", "bogus"), ("--target", "nfkc")] {
        let err = home.usage_error(&["convert", "~/w", option, value]);
        assert!(err.contains(&format!("invalid value '{value}'")), "{err}");
        assert!(err.contains("possible values"), "{err}");
    }
    let err = home.usage_error(&["config", "add", "~/w", "--action", "Watch"]);
    assert!(err.contains("invalid value 'Watch'"), "{err}");
    let err = home.usage_error(&["config", "remove", "0"]);
    assert!(err.contains("invalid value '0'"), "{err}");
    assert!(err.contains("1 or greater"), "{err}");
    for last in ["bogus", "1x"] {
        let err = home.usage_error(&["log", "show", "--last", last]);
        assert!(err.contains(&format!("invalid value '{last}'")), "{err}");
        assert!(err.contains("optional unit"), "{err}");
        assert!(err.contains("'boot'"), "{err}");
    }
    let out = home.json(&[
        "convert",
        "~/w",
        "--mode",
        "Top_Level",
        "--target",
        "NFD",
        "--no-protect",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(out["target"], "nfd");
    assert!(!home.config_file().exists());
}
