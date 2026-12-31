# AGENTS.md

This file provides guidance to agentic coding tools when working with code in this repository. `CLAUDE.md` is a symlink to this file for tools that only read that name.

## Project Overview

**monitord** is a Linux tool that collects systemd health metrics via D-Bus and outputs them as JSON. It monitors systemd units, networkd interfaces, PID 1 stats (via procfs), timers, containers/machines, and D-Bus daemon statistics. Configuration is INI-based (default: `/etc/monitord.conf`).

## Build & Development Commands

```bash
cargo build                          # Debug build
cargo build --release --all-features # Release build (optimized for size via LTO)
cargo test                           # Run all 23 unit tests
cargo test --lib                     # Library tests only
cargo test <test_name>               # Single test
cargo clippy                         # Lint
cargo fmt --check                    # Format check
cargo fmt                            # Auto-format
cargo run -- -c monitord.conf -l debug  # Run locally with debug logging
```

**Non-Linux development:** Use the Docker container (`docker build .` — Fedora Rawhide with systemd). Tests and runtime require systemd.

**Integration test (varlink, D-Bus, machines):** anything touching varlink, D-Bus
collection, or machines (including dependency bumps like zbus/zlink) must be
verified end to end with:

```bash
python3 varlink_integration_unittests.py              # helper unit tests
python3 varlink_integration_test.py --repo "$PWD"     # needs docker
```

This is what the `varlink-integration` GitHub Action runs. It builds monitord
in the Docker image, boots nspawn fixture machines (`testbox`,
`testbox-current`), and asserts varlink/D-Bus output parity. It also covers
machine collection per capability set (including the `MachineConnector`
PID-namespace helper), so no root or host containers are needed. Run it
yourself rather than leaving machine collection "untested".

**D-Bus proxy regeneration:** `zbus-xmlgen system org.freedesktop.systemd1 /org/freedesktop/systemd1/unit/...` — output goes in `src/dbus/`.

**Releasing a new version:**

1. Increment the version in `Cargo.toml`
2. Run `./build_docs.sh` to regenerate docs
3. Commit with message: `Move to version X.Y.Z for release + update docs`
4. If you have commit bit, push directly to main. Otherwise, push a branch and open a PR.
5. Cut a GitHub release: `gh release create X.Y.Z --title "X.Y.Z" --generate-notes`

## Architecture

Single-crate project (both library and binary). The binary (`main.rs`) parses CLI args and loads config; the library (`lib.rs::stat_collector()`) orchestrates collection.

### Data Flow

1. `main.rs` → CLI parsing (clap) + config loading (configparser INI)
2. `lib.rs::stat_collector()` → spawns collectors in parallel via `tokio::task::JoinSet`
3. Each collector communicates with systemd over D-Bus using async zbus proxies
4. Results merged into `MonitordStats` behind `Arc<RwLock<>>`
5. Output formatted as JSON (compact, pretty, or flat dot-notation) via `json.rs`

### Key Modules

- `config.rs` — INI config parsing into typed `Config` struct; controls which collectors are enabled
- `units.rs` — Systemd unit counting and per-service stats (with allowlist/blocklist)
- `networkd.rs` — systemd-networkd interface state tracking
- `pid1.rs` — PID 1 process stats from procfs (Linux-only, gated with `cfg(target_os = "linux")`)
- `self_stats.rs` — monitord's own CPU, memory, FD, IO and pressure stats, from `/proc/self` and its cgroup
- `system.rs` — Systemd version and system state
- `timer.rs` — Timer unit statistics
- `machines.rs` — Container stats; recursively opens D-Bus connections to each container and collects the same stat types
- `dbus_stats.rs` — D-Bus daemon statistics (supports both dbus-broker and dbus-daemon)
- `security.rs` — `systemd-analyze security` exposure scores, cached in memory and on disk
- `dbus/` — Auto-generated zbus proxy interfaces (via `zbus-xmlgen`); do not hand-edit

### Run Modes

- **One-shot** (default): collect once and exit (for systemd timers/cron)
- **Daemon**: continuous collection with configurable refresh interval (`daemon_stats_refresh_secs`)

## Code Conventions

- Always run `cargo fmt` before committing
- Async throughout using tokio runtime
- Error handling: `anyhow::Result` for top-level, `thiserror` for typed errors
- Enums use `strum` for string conversion and `int-enum`/`serde_repr` for integer mapping
- Tests are inline `#[cfg(test)] mod tests` blocks using `tempfile` for config fixtures
- No rustfmt.toml or clippy.toml — default settings apply
- Release profile strips symbols and uses `opt-level = "z"` (size optimization)
- Prefer IPv6 where ever possible
- Use as little deps and possible
- Keep the binary size down so we are an option for embedded systems
- Move to using varlink APIs where ever possible as they become available
- Keep the varlink support requirements in README.md up to date when adding,
  changing, or removing varlink endpoints (minimum systemd version per endpoint)
- When adding new output values, add them to the sample json-flat output in
  README.md (the `### json-flat` block under Output Formats), in sorted key
  order to match the `BTreeMap` flat output, AND to the `EXPECTED_FLAT_JSON`
  fixture in `src/json.rs` (plus its `return_monitord_stats()` builder, which
  uses exhaustive struct init with no `..Default::default()` so the compiler
  forces the update). Run the binary and diff real output against both
  samples to catch anything missed.
- Exception: do not add `machines.<name>.*` keys to that sample. They are the
  same keys as the top level namespaces, just prefixed per machine, so listing
  them only doubles the block. The `## Machines support` section documents the
  prefix instead.
