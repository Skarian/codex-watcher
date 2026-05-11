# codex-watcher

`codex-watcher` is a macOS TUI for watching the desktop Codex app's
energy impact while it is running.

It tracks the running Codex.app process family, splits activity into simple
scopes, and shows live Energy Impact charts plus a scrollable process table.

![codex-watcher dashboard](docs/screenshot.png)

## What It Shows

- `Total`: all tracked Codex activity
- `App`: Codex.app, renderers, GPU process, and app-server
- `Jobs`: shells, tools, MCP servers, and commands launched by Codex
- `Other`: Codex-related processes outside the active app tree
- `Energy`: estimated per-process impact from CPU plus RAM pressure

The score is a relative signal, not measured watts. It is intended for comparing
moments, scopes, and processes on the same machine.

## Install

```sh
cargo install --git https://github.com/Skarian/codex-watcher
```

## Requirements

- macOS
- Rust and Cargo for installation from source
- Codex desktop app installed and running
- A terminal with Unicode and color support

## Develop

```sh
cargo run
```

Useful keys:

- `1`, `2`, `3`, `4`: inspect a dashboard panel
- `Esc`: return to the dashboard
- `+` / `-`: zoom the timeline
- `Space`: pause or resume
- mouse wheel: scroll processes
- `?` or `h`: help
- `q`: quit

## Demo And Checks

```sh
cargo run -- --demo
cargo run -- --demo --snapshot
cargo test
```

`codex-watcher` uses `ps` and does not require sudo.
