# Development Environment Setup

## Overview

The Homebrew-installed version and local development builds share the same service label (`io.github.elgar328.nfd2nfc`), which causes conflicts. When switching between them, always clean up the active one first.

## Switching to Development (brew → dev)

```bash
# 1. Uninstall the Homebrew version (the watcher detects binary removal and auto-cleans the plist after about 30 s)
brew uninstall nfd2nfc

# 2. Build the release binary
cargo build --release

# 3. Run the TUI (automatically generates the plist and registers the LaunchAgent)
cargo run --bin nfd2nfc
```

## Development Workflow

After making code changes:

- **nfd2nfc changes only**: Run `cargo run --bin nfd2nfc` to test immediately.
- **Watcher changes**: Run `cargo build --release`. A running watcher notices its binary was replaced and restarts itself with the new build within a few seconds (it logs `The watcher binary was replaced. Restarting with the new one.`). A watcher built before this behavior has to be restarted from the TUI or CLI once. macOS treats each build as a new app, so the restarted watcher may wait for a folder access dialog; the TUI and `nfd2nfc status` then show which folder it is waiting to open.
- **Config changes**: The watcher applies them by itself; `nfd2nfc status` shows `Config applied: yes` once it has.
- **Startup scan vs. change history**: After a clean stop the watcher saves `~/Library/Caches/nfd2nfc/resume-state` and the next start replays the FSEvents history instead of scanning. To force a full startup scan, stop the watcher, delete that file, then start it (a restart saves the file again when it stops, once the startup scan has finished). Rebuilding the watcher also forces one, since the file is tied to the exact build. The watcher logs `Resuming from the change history…` or `Startup scan of …`.
- **Scan cost**: `nfd2nfc-watcher --scan-benchmark <DIR> [--background]` walks a folder like the startup scan without renaming anything and prints the time and CPU used. `--background` runs at the same priority as the watcher's startup scan.

## Switching Back to Homebrew (dev → brew)

```bash
# 1. Start the watcher from the TUI or CLI and confirm it is running

# 2. Remove the development binary (the watcher detects removal and auto-cleans the plist after about 30 s)
cargo clean

# 3. Reinstall the Homebrew version
brew install nfd2nfc
```
