# nfd2nfc

[![Homebrew](https://img.shields.io/homebrew/v/nfd2nfc)](https://formulae.brew.sh/formula/nfd2nfc)
[![Release](https://img.shields.io/github/v/release/elgar328/nfd2nfc)](https://github.com/elgar328/nfd2nfc/releases)
[![CI](https://github.com/elgar328/nfd2nfc/actions/workflows/ci.yml/badge.svg)](https://github.com/elgar328/nfd2nfc/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/elgar328/nfd2nfc)](https://github.com/elgar328/nfd2nfc#license)

[![한국어](https://img.shields.io/badge/lang-한국어_↗-blue)](docs/README.ko.md)

> [!NOTE]
> **nfd2nfc is now on homebrew-core!** If you previously installed via the tap, see [Migration](#migration).

A macOS tool that watches directories and converts NFD filenames to NFC in real time, ensuring cross-platform compatibility.

## What is NFD/NFC?

Unicode has two main ways to represent composed characters such as Korean Hangul, accented Latin (é, ü, ñ), Japanese kana (が, ぱ), and more:

- **NFC** (Composed): One codepoint per character — `가` = `U+AC00`
- **NFD** (Decomposed): Base + combining marks — `가` = `U+1100 U+1161`

macOS stores filenames in NFD, while Windows and Linux use NFC. This mismatch causes problems when sharing files across platforms:

- Hangul syllables appear as decomposed jamo (e.g., 한글 → ㅎㅏㄴㄱㅡㄹ)
- Accented characters may render or sort incorrectly
- Git sees identical files as untracked or modified
- Cloud sync and archive tools fail to match paths

**nfd2nfc** provides an interactive TUI, a scriptable CLI, and a background watcher service that handles conversion automatically.

## Features

- **Real-time monitoring** — Converts NFD filenames to NFC as soon as they appear
- **Doesn't miss files** — Folders moved, copied, or extracted into a watched directory are converted with everything inside them, names created while the watcher was off are converted when it starts, and folders are rescanned if macOS drops file system events. After a clean stop, the next start reads only what changed from macOS's change history instead of walking every watched folder, and walks them all whenever it cannot rely on that history
- **Live config** — Changes to the config take effect without restarting the watcher
- **Flexible watch paths** — Watch folders with or without their subfolders, and exclude the ones you don't want
- **Protect patterns** — Never rename items inside apps, photo libraries, hidden folders, and system locations
- **Manual conversion** — Convert filenames between NFD and NFC, individually or recursively
- **Log viewer** — Review past watcher logs or follow new entries live
- **Intuitive TUI** — Every keybinding is shown on screen, with full mouse support
- **CLI mode** — Script and AI-agent friendly, with `--json` output and `--dry-run` previews

## Home

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/home.png" alt="Home" width="750" />

The Home tab displays the current watcher service status and provides controls to start, stop, or restart it.

## Config

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/config.png" alt="Config" width="750" />

The Config tab has two views: **Watch paths** and **Protect patterns**. Press `w` or `p` (or click a title) to switch between them.

**Watch paths** are the directories the watcher monitors. Each entry has one action:

| Action | Effect |
|---|---|
| `watch` | Converts everything inside the directory, including subdirectories |
| `watch_top_level` | Converts only the items directly inside the directory |
| `exclude` | Leaves the directory, its own name, and everything inside it untouched |

When entries overlap, the more specific (deeper) one wins. A configured directory's own name, and the names of the folders that contain it, are never changed, so the configured paths keep matching.

A watched directory does not extend into another volume mounted inside it, such as a disk image or a network share mounted there. To convert names on that volume, add its folder as its own entry. The name of the folder a volume is mounted on is never changed.

**Protect patterns** are items that are never renamed, by the watcher or by manual conversion while Protect is on. A pattern is either:

- a **name** such as `*.app` or `.*` (`*` and `?` are wildcards), matched against every file and folder name, or
- a **path** starting with `/` or `~/` such as `~/Library`, which protects that folder and everything inside it.

Matching ignores letter case and Unicode normalization. Patterns are judged inside a watched directory, so you can still watch a folder inside a protected location, for example iCloud Drive inside `~/Library`. With Protect on, a manual conversion also refuses a target that is protected or lies inside a protected location, judged the same way: from the watched directory that contains it, otherwise from `/`. The defaults protect `~/Library`, macOS system folders, hidden items, app bundles, and media libraries. Press `r` to restore them.

`exclude` only limits what the watcher monitors, while protect patterns also apply to manual conversion. An exclude path keeps applying while its folder does not exist, so a folder created there later is left alone too.

Changes apply right away, whether they are made in the TUI, with the CLI, or by editing the config file. When a change starts covering new places, those are scanned. If the file cannot be read, the watcher keeps the previous config. Run `nfd2nfc config check <path>` to see what the watcher does with a path and which rule decides it (it fails while the config file cannot be read).

The config file is `~/.config/nfd2nfc/config.toml`:

```toml
config_version = 3

protect_patterns = [
    "~/Library",
    ".*",
    "*.app",
]

[[paths]]
path = "~/Documents"
action = "watch"

[[paths]]
path = "~/Documents/Archive"
action = "exclude"
```

## Logs

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/logs.png" alt="Logs" width="750" />

The Logs tab lets you browse past watcher logs and follow new entries in real time. Logs are stored in macOS system logs, and retention is managed by the OS.

## Browser

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/browser.png" alt="Browser" width="750" />

The Browser tab lets you inspect files and directories for their Unicode normalization form and convert them directly. The watcher also converts existing names in watched directories when it starts, so use this tab for places it does not watch or to convert names to NFD.

While **Protect** is on, conversions skip items that match protect patterns, and a selection that is itself protected is not converted (for example in `~/Library` outside your watched directories, or in `/tmp`). Press `p` to turn it off and convert protected items as well. It turns back on when you leave the tab. If the config file cannot be read, conversions with Protect on are refused instead of falling back to the default patterns: fix the file, or turn Protect off (`--no-protect` in the CLI).

Names that mix composed and decomposed characters are shown as **Mixed** and convert to NFC.

Folder conversions (here and in the CLI) also skip iCloud folders whose contents are not downloaded, so they are not downloaded just to be converted, and report how many were skipped.

## CLI Mode

Running `nfd2nfc` without arguments launches the TUI. Add a command to use CLI mode. Run `nfd2nfc <command> --help` for detailed options.

```
nfd2nfc status [--json]
nfd2nfc watcher start|stop|restart
nfd2nfc config list [--json]
nfd2nfc config add <path> [--action watch|watch_top_level|exclude] [--dry-run] [--json]
nfd2nfc config remove <index> [--dry-run] [--json]
nfd2nfc config protect list [--json]
nfd2nfc config protect add|remove <pattern> [--dry-run] [--json]
nfd2nfc config protect reset [--dry-run] [--json]
nfd2nfc config check <path>... [--json]
nfd2nfc convert <path> [--mode name|top_level|recursive] [--target nfc|nfd] [--no-protect] [--dry-run] [--json]
nfd2nfc log show [--last 30m] [--json]
nfd2nfc log stream [--json]
```

Commands exit with status 1 on an error, including a conversion that leaves some items unconverted (the report, or JSON, is still printed). A conversion refused as protected also exits with status 1 and prints nothing to stdout. Arguments that cannot be parsed (an unknown option, or a value such as `--mode bogus`, `config remove 0` or `log show --last 1x`) exit with status 2.

Example:

```
$ nfd2nfc status
Watcher:          running
Version:          3.0.0
Binary:           /opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc
Watcher binary:   /opt/homebrew/Cellar/nfd2nfc/3.0.0/bin/nfd2nfc-watcher
Config:           ~/.config/nfd2nfc/config.toml
Config applied:   yes
Plist:            ~/Library/LaunchAgents/io.github.elgar328.nfd2nfc.plist
Registered paths: 6 total (4 active, 1 redundant, 1 not found)
Protect patterns: 16
Full Disk Access: granted
Update:           up to date
```

## Limitations

nfd2nfc solves the root cause of filenames breaking across operating systems — macOS storing them in NFD. However, other software (browsers, email services, cloud storage, messaging apps, archive tools, etc.) may independently convert filenames to NFD when transferring files. This is application-level behavior outside the scope of nfd2nfc.

Names are converted only on volumes that store them as renamed. HFS+ always stores names decomposed, case-sensitive APFS keeps the form a name was created in, and exFAT, FAT and UDF show names decomposed on macOS whatever they store, so names on those volumes are left as they are (logged once per volume).

## Installation

Requires [Homebrew](https://brew.sh).

```bash
brew install nfd2nfc
```

Then run it:

```bash
nfd2nfc
```

On first launch, the watcher service is automatically registered as a LaunchAgent. After that, you can start and stop it from the TUI or CLI. If the watcher fails, it is started again; after three failures within ten minutes it stays stopped until you start it.

### Permissions

When the watcher starts watching a folder protected by macOS privacy settings (such as Desktop or Documents), macOS may ask whether to allow access. Until you answer, the watcher waits; the TUI shows **Waiting** with the folder, and `nfd2nfc status` shows `running, waiting to open <folder>`.

If macOS repeatedly prompts for folder access when the watcher converts files, grant **Full Disk Access** to the watcher binary:

1. Run `which nfd2nfc-watcher` to find the binary path
2. Open **System Settings → Privacy & Security → Full Disk Access**
3. If `nfd2nfc-watcher` is already listed, remove it completely (click `-`, not just toggle off)
4. Click `+`, press `Cmd+Shift+G`, paste the path from step 1, and add it
5. Run `nfd2nfc status` and verify that **Full Disk Access** shows `granted`

After upgrading to a new version, you must re-do the steps above to grant Full Disk Access again.

> **Note:** On macOS Tahoe 26.1–26.2, Full Disk Access does not take effect for command-line binaries due to a system bug. This is resolved in macOS 26.3.

### Migration

Starting with v2.0.7, nfd2nfc moved from the personal tap to homebrew-core. If you are using v2.0.6 or earlier, migrate with:

```bash
brew uninstall nfd2nfc
brew untap elgar328/nfd2nfc
brew install nfd2nfc
```

### Upgrading

```bash
brew upgrade nfd2nfc
```

When you upgrade from 3.0 or later, a running watcher restarts itself with the new version.

If you have granted Full Disk Access, you must reconfigure it after upgrading. Then run `nfd2nfc watcher restart`, so that the startup scan covers the folders it could not read before.

**Upgrading from 2.x:** a running 2.x watcher stops and unregisters itself during the upgrade. Run `nfd2nfc` (or `nfd2nfc watcher start`) once afterwards to register and start the new one. Version 3.0 also changes the config format. The first time you run `nfd2nfc` after upgrading, your config is converted automatically (`ignore` → `exclude`, `children` → `watch_top_level`; an `ignore` entry with `children` mode now excludes everything below it; of several entries for the same folder, only the one 2.x used is kept) and the default protect patterns are added. The previous file is kept as `~/.config/nfd2nfc/config.toml.v2.bak`. The first time the watcher starts after upgrading, it also converts NFD names that already exist in your watched directories. If you grant Full Disk Access after that, restart the watcher so that this scan runs again.

## Uninstallation

```bash
brew uninstall nfd2nfc
```

## License

[MIT](LICENSE)
