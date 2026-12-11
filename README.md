# nfd2nfc

[![Homebrew](https://img.shields.io/homebrew/v/nfd2nfc)](https://formulae.brew.sh/formula/nfd2nfc)
[![Release](https://img.shields.io/github/v/release/elgar328/nfd2nfc)](https://github.com/elgar328/nfd2nfc/releases)
[![CI](https://github.com/elgar328/nfd2nfc/actions/workflows/ci.yml/badge.svg)](https://github.com/elgar328/nfd2nfc/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/elgar328/nfd2nfc)](https://github.com/elgar328/nfd2nfc#license)

[![한국어](https://img.shields.io/badge/lang-한국어_↗-blue)](docs/README.ko.md)

A macOS tool that watches directories and converts NFD filenames to NFC in real time, ensuring cross-platform compatibility.

## What is NFD/NFC?

Unicode has two main ways to represent composed characters such as Korean Hangul, accented Latin (é, ü, ñ), Japanese kana (が, ぱ), and more:

- **NFC** (Composed): One codepoint per character — `가` = `U+AC00`
- **NFD** (Decomposed): Base + combining marks — `가` = `U+1100 U+1161`

macOS stores filenames in NFD, while Windows and Linux use NFC. This mismatch causes problems when sharing files across platforms:

- Hangul syllables appear as decomposed jamo (e.g., 한글 → ㅎㅏㄴㄱㅡㄹ)
- Japanese kana lose their voicing marks (e.g., ガ → カ゛, パ → ハ゜)
- Accented characters may render or sort incorrectly
- Git sees identical files as untracked or modified
- Cloud sync and archive tools fail to match paths

**nfd2nfc** provides an interactive TUI, a scriptable CLI, and a background watcher service that handles conversion automatically.

## Features

- **Automatic conversion** — Runs in the background and converts NFD filenames to NFC in the folders you choose
- **Lightweight** — Idle memory stays at 2.2 to 2.4 MB even with 1,000,000 items watched, with almost no CPU
- **Flexible watch paths** — Watch folders with or without their subfolders, and exclude the ones you don't want
- **Protect patterns** — Never rename apps, photo libraries, hidden folders, system locations and more, or anything inside them
- **Manual conversion** — Convert filenames between NFD and NFC, individually or recursively
- **Log viewer** — Review past watcher logs or follow new entries live
- **Intuitive TUI** — Every keybinding is shown on screen, with full mouse support
- **CLI mode** — Script and AI-agent friendly, with `--json` output and `--dry-run` previews

## Home

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/home.png" alt="Home" width="750" />

The Home tab displays the current watcher service status and provides controls to start, stop, or restart it.

## Config

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/config.png" alt="Config" width="750" />

The Config tab manages watched folders and protect patterns. Each folder is set to **Watch** to include its subfolders, **Watch (top level)** for its direct contents only, or **Exclude** to leave it out. Protect patterns such as `~/Library` or `*.app` keep items from being renamed.

## Logs

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/logs.png" alt="Logs" width="750" />

The Logs tab lets you browse past watcher logs and follow new entries in real time. Logs are stored in macOS system logs, and retention is managed by the OS.

## Browser

<img src="https://github.com/elgar328/nfd2nfc/releases/download/assets/browser.png" alt="Browser" width="750" />

The Browser tab lets you inspect files and folders for their Unicode normalization form and convert them directly.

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

Commands exit with 2 on an invalid command or option, and with 1 on any other error, including items left unconverted or a refused conversion.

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

## Why not plain NFC?

Plain NFC does more than compose decomposed characters. It also replaces CJK compatibility ideographs with unified ones: `神` U+FA19 becomes `神` U+795E, and the two look different in Japanese fonts.

nfd2nfc composes only the decomposed parts of a name and leaves every other character as it is. Decomposed Hangul, kana and accented letters compose exactly as with plain NFC.

## Limitations

nfd2nfc solves the root cause of filenames breaking across operating systems — macOS storing them in NFD. However, other software (browsers, email services, cloud storage, messaging apps, archive tools, etc.) may independently convert filenames to NFD when transferring files. This is application-level behavior outside the scope of nfd2nfc.

Names on disks formatted as HFS+, case-sensitive APFS, exFAT, FAT or UDF (such as USB sticks, SD cards and older Mac drives) are left as they are, since those formats do not keep a converted name.

## Installation

Requires [Homebrew](https://brew.sh).

```bash
brew install nfd2nfc
```

Then run it:

```bash
nfd2nfc
```

On first launch, the watcher service is automatically registered as a LaunchAgent. After that, you can start and stop it from the TUI or CLI.

### Permissions

If macOS repeatedly prompts for folder access when the watcher converts files, grant **Full Disk Access** to the watcher binary:

1. Run `which nfd2nfc-watcher` to find the binary path
2. Open **System Settings → Privacy & Security → Full Disk Access**
3. If `nfd2nfc-watcher` is already listed, remove it completely (click `-`, not just toggle off)
4. Click `+`, press `Cmd+Shift+G`, paste the path from step 1, and add it
5. Run `nfd2nfc status` and verify that **Full Disk Access** shows `granted`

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

If you have granted Full Disk Access, you must reconfigure it after upgrading.

## Uninstallation

```bash
brew uninstall nfd2nfc
```

## License

[MIT](LICENSE)
