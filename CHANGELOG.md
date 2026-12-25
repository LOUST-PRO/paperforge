# Changelog

All notable changes to `paperforge` are documented here. The format
is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **`paperforge-tray` per-monitor Previous + global Previous all**.
  The SNI tray menu now exposes a "Previous wallpaper" entry under
  each monitor submenu and a "← Previous all" entry next to
  "Rotate all now →", so the operator can retreat through the
  playlist from the panel without touching the terminal. Both
  retreat variants shell out to `paperforge-rotate.sh --previous`
  with the same skip-blacklist + skip-orientation-mismatch logic
  as the forward direction, just walked backward
  (`(idx - 1 + n) % n` with wrap-around for small playlists).
- **`paperforge-tray` Open GUI menu entry**. The SNI tray now
  exposes an "Open GUI" item next to "Open TUI" that spawns the
  `paperforge-gui` GPUI Wayland window on activation. Spawn is
  fire-and-forget with detached stdin/stdout/stderr so a slow
  window boot (Wayland surface allocation, font load) does not
  block the ksni D-Bus loop; if `paperforge-gui` is not on
  `$PATH`, the activation logs an error to
  `journalctl --user -u paperforge-tray.service` and falls through
  silently (SNI does not support modal notifications).
- Header rows in the tray menu now show `← prev | current | next →`
  (instead of just `current → next`) so the labels match what each
  action will actually apply. `MonitorState` gained a `previous`
  field computed in `read_playlists` from the same state file
  (`$XDG_RUNTIME_DIR/paperforge-rotate-state.json`) used by the
  bash orchestrator.
- `Direction` enum + `as_flag` helper in `paperforge-tray::main`,
  with `Direction::Forward` mapping to the empty string (no flag,
  backward compatible) and `Direction::Previous` mapping to
  `--previous`. 6 new unit tests cover the wrap-around math at
  both boundaries (`idx=0` and `idx=n-1`) and the flag composition
  for all 4 spawn-arg combinations (forward/previous ×
  monitor/no-monitor).
- **Portrait auto-skip heuristic**: orientation-aware skip in the
  per-playlist rotation loop. Wallpapers whose physical orientation
  (portrait vs landscape) contradicts the monitor's orientation are
  skipped automatically, so a 9:16 Workshop scene never lands on a
  16:9 monitor again. Detection works on `scene.pkg`
  (`orthogonalprojection` block for Workshop scenes), `ffprobe`
  shell-out with 5s timeout for video workshops, and inline PNG
  IHDR / JPEG SOF0 header parsing for image workshops. Web workshops
  (`index.html`) return `Unknown` and pass through by default.
- `paperforge orientation <PATH>` CLI subcommand with `--json`
  output (`paperforge-core::orientation::detect`).
- New `monitor_orientation` and `orientation_fallback` fields on
  the playlist JSON schema, both optional with safe defaults
  (`landscape` + `allow`). Existing playlists pick up portrait
  filtering automatically — no opt-in required.
- `paperforge-core::orientation::orientation_compatible(monitor,
  scene, fallback)` pure decision function with a truth table
  covering 12 monitor/scene/fallback combinations (rustdoc).
- `crates/paperforge-core/tests/orientation-skip-smoke.sh` — 12
  integration assertions covering synthetic + live Steam-library
  workshops (portrait 1080x1920, 1080x2400, 2395x3500; landscape
  1920x1080; square 1080x1080), CLI `--json` shape, and bash-helper
  cache hit.
- `crates/paperforge-cli/tests/cli.rs` — 6 integration tests using
  `CARGO_BIN_EXE_paperforge` (no extra deps).
- Real SIGSTOP/SIGCONT round-trip test using a `sleep` child + `/proc/<pid>/status`
  state inspection.
- `Inventory` edge-case tests: video-typed projects, unknown type,
  corrupt `project.json` mid-scan, empty inventory.
- `Config` tests: extra_sources roundtrip, backend construction,
  source_roots inclusion.
- `AudioCommand` serialization test (kebab-case lowercase).

### Performance
- The governor's process scan reads `/proc/<pid>/stat` (the parent
  link) only when the exclusion can change the answer: a process that
  matches the game patterns **and** an excluded Steam application in
  the tree. Measured on the reference host with `--bench 20`, the scan
  costs 32.4 ms with no Steam launch (31.6 ms before this change) and
  52.4 ms while the excluded application runs (34.2 ms before) — the
  extra read is paid only in the configuration that was broken.
- Operator bash helper `paperforge-orientation-detect.sh` caches
  results in `$XDG_CONFIG_HOME/paperforge/orientation-cache.json`
  keyed by workshop ID + scene.pkg mtime. Cache hit cost is a
  single `jq` lookup (~ms); cache miss runs the CLI parser
  (~50–300ms fork+exec).
- `list_pids` no longer spawns `pgrep` subprocess — direct `/proc`
  read is ~30x faster on a ~1000 PID system.

### Changed
- `LweBackend::list_pids` now walks `/proc/<pid>/cmdline` directly
  instead of `pgrep -f linux-wallpaperengine`. Robust to
  `/proc/<pid>/comm` being truncated to 15 chars (TASK_COMM_LEN),
  eliminates false positives when cwd contains the pattern substring,
  faster (no subprocess fork), and testable via a sync helper.
- `BackendKind::process_basename` renamed to `process_pattern` to
  better reflect that it's a substring match. Deprecated alias kept
  for backward compatibility until 0.2.0.
- Removed dead `unused_to_silence_warnings` fn from `cli/src/main.rs`.

### Fixed
- **The governor no longer pauses its own wallpaper.** The Proton
  runtime of the Wallpaper Engine (Steam AppID `431960`) matches the
  game patterns — the launcher carries `Proton - Experimental/proton`
  and the wineserver carries `/bin/wine` — so `game_process` was true
  on every poll and the daemon sent `SIGSTOP` to every background it
  manages. The governor was stopping itself. The exclusion is by
  **Steam AppID** (`PAPERFORGE_GOV_EXCLUDE_APP_IDS`, a CSV, default
  `431960`) and it propagates to the descendants of the launcher,
  because the wineserver hangs from it and does not carry the AppID in
  its command line. The exclusion is global to the scan: a process
  excluded for one output is excluded for every output. `GAME_PATTERNS`
  is unchanged — a real game is still a game.
- **The legacy `LZT_WGOV_*` names are read again.** The README
  documented the migration to `PAPERFORGE_GOV_*`, but the code only
  read the new prefix: the host configuration file and the unit's
  `Environment=LZT_WGOV_MODE=aggressive` were dead, and the poll
  period fell back to the 500 ms default — the regression the host
  configuration file documents as fixed on 2026-11-27. Every setting
  now reads `PAPERFORGE_GOV_<NAME>` and falls back to
  `LZT_WGOV_<NAME>` (priority: `PAPERFORGE` > `LZT_WGOV` > default),
  the poll period included.
- **A wallpaper switch no longer aborts when the new process is slow to
  start.** `bind()` waited a fixed 50 ms after spawning the new LWE and
  then checked that the process was the LWE. On a loaded host the child
  can need longer than that to be scheduled and exec its binary, so the
  check ran against the pre-`exec` command line, the PID-recycling
  defence rejected it, and the transition aborted with "new LWE died
  during transition grace" — for a process that was alive. The old
  wallpaper was kept and the new one killed, so the wallpaper did not
  change. The wait is now a poll of the condition it waits for, and the
  failure message tells "the process died" from "the process never
  showed the expected command line".

### Performance
- `list_pids` no longer spawns `pgrep` subprocess — direct `/proc`
  read is ~30x faster on a ~1000 PID system.

## [0.1.0] — 2026-07-28

### Added
- Initial release of `paperforge`.
- Workspace with 3 crates:
  - `paperforge-core` — lib (inventory, paths, backend, audio,
    playlist, config, error)
  - `paperforge-cli` — `paperforge` binary with 8 subcommands
  - `paperforge-tui` — placeholder, eventual TUI crate
- `WallpaperBackend` trait + `LweBackend` impl (POSIX signals:
  SIGSTOP/SIGCONT for pause/resume, SIGUSR1/SIGUSR2 for audio).
- `LweAudioController` (toggle/mute/unmute via SIGUSR1/SIGUSR2/SIGCONT).
- `Playlist` + `PlaylistStore` (JSON files in
  `$XDG_CONFIG_HOME/paperforge/playlists/`).
- `Inventory` scanner (walkdir + mtime, detects Workshop scenes +
  loose images + loose videos).
- `default_paths` auto-detect (native Steam + Flatpak + `~/Wallpapers`).
- `Config` + `ConfigPaths` (TOML at `config.toml`).
- 24 unit tests covering all public APIs.

### Provenance
- Designed to focus on what's missing in generic Wayland wallpaper
  switchers (per-monitor playlists, audio control via signals, etc).
- License: MIT.
- Backend: [`louzt/linux-wallpaperengine`](https://github.com/louzt/linux-wallpaperengine) (GPL-3.0) via IPC.

[Unreleased]: https://github.com/LOUST-PRO/paperforge/compare/0.1.0...HEAD
[0.1.0]: https://github.com/LOUST-PRO/paperforge/releases/tag/0.1.0
