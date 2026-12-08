# Development Guide

## Development Environment Setup

See [DEV-ENV-SETUP.md](DEV-ENV-SETUP.md) for switching between Homebrew and development builds.

## Test Data

Running `tools/generate_test_data.py` generates a test directory at `tools/test_data/` with NFD filenames in Korean, French, Japanese, Vietnamese, and more (10,000 entries by default). The output is deterministic, so it can be used to verify conversion behavior. Pass a folder to generate it there instead.

```bash
python tools/generate_test_data.py [DIR]
```

## Testing with --HEAD

`brew install --HEAD nfd2nfc` installs directly from the main branch. This is useful for testing changes that require an actual Homebrew installation (e.g., service registration, plist paths, Full Disk Access behavior).

```bash
brew install --HEAD nfd2nfc
brew unlink rust
```

Building from source installs Homebrew's `rust` as a build dependency and keeps it, with `cargo` and `rustc` linked into `/opt/homebrew/bin`, where they can shadow rustup's `~/.cargo/bin` and break other projects. `brew unlink rust` removes only those links; Homebrew still builds HEAD upgrades with it. Run it again after a HEAD install or upgrade, and check that `which cargo` shows `~/.cargo/bin/cargo`.

To switch back to the latest release:

```bash
brew uninstall nfd2nfc
brew install nfd2nfc
```

## Release

See [RELEASING.md](RELEASING.md) for the release process.
