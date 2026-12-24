# `paperforge-governor`

> Pause the wallpaper nobody is looking at — and keep the one they are.
>
> 📖 **Workspace overview & install**: see the [main README](https://github.com/LOUST-PRO/paperforge).

`linux-wallpaperengine` runs **one process per monitor** (`--screen-root
<output>`). Three animated wallpapers at 30 FPS cost real GPU time and VRAM —
on a battery-powered or integrated GPU that shows up as lost battery life, and
on any machine as a fan that spins up. This governor watches what is actually
on screen and pauses the wallpapers that nobody is looking at.

It is a **complementary crate** of the `paperforge` workspace: the library
lives in `paperforge-core`, the decision rules live here.

## The model: cost / opportunity, per monitor

| Opportunity | Screen | Action |
|---|---|---|
| **0** | the monitor is fully covered by a fullscreen window | **pause.** Freezing it changes nothing on screen and frees GPU/CPU. |
| **> 0** | a terminal or a browser covers half of the monitor | **keep running.** Freezing it is visible and annoying. |

The default rule is therefore *pause what nobody sees*. The extra rules
(host pressure, heavy compilations, extreme load) are **opt-in**, because
they trade *visible* wallpaper for throughput.

Pausing means `SIGSTOP` to that monitor's wallpaper process: it keeps the
**last painted frame**, and `SIGCONT` resumes it without a flicker.

## Why per monitor

An earlier design paused *every* wallpaper as soon as it saw a game, no
matter which monitor was being watched: a fullscreen game on the external
display also froze the secondary panel, where the wallpaper *was* visible.

## Rules

| Rule | Trigger | Scope | Default |
|---|---|---|---|
| `FullscreenCover` | the monitor is fully covered (≥ 98 % of its area) | that monitor | on |
| `Game` | a game window on that monitor (depends on the mode) | that monitor | on |
| `Game` (by process) | a game with no Wayland window (Steam/Proton/gamescope/Wine) | all monitors | on |
| `HeavyCompile` | a heavy compiler or shader translator is running | all monitors | off (opt-in) |
| `PressureLowVisibility` | host pressure (PSI) and low visibility on that monitor | that monitor | off (opt-in) |
| `ExtremeLoad` | extreme host load (PSI critical, io full, or VRAM + pressure) | all monitors | off (opt-in) |
| release | extreme load → terminate the wallpaper of the covered monitors (frees VRAM) | covered monitors | off (opt-in) |

## Architecture

```text
  CompositorSource ──▶ composition_states ──┐
  (niri today)         (pure, in policy)    │
                                             ├──▶ decide ──▶ OutputDecision
  proc_scan (one /proc pass) ──▶ wallpapers ─┘      │
                                                    ▼
                                         FpsController (SIGSTOP/SIGCONT)
```

| Module | Responsibility |
|---|---|
| `compositor` | the **seam**: normalised geometry, one implementation per compositor |
| `proc_scan` | one pass over `/proc` per poll — the wallpaper processes, the games, the heavy compiles |
| `policy` | the rule table: pure functions, fully unit-tested |
| `pressure` | PSI (`/proc/pressure`) and iGPU VRAM/busy (`/sys/class/drm`) |
| `controller` | applies a decision through `paperforge_core::fps_control::FpsController` |
| `governor` | one cycle: gather, decide, apply |
| `respawn` | brings a released wallpaper back (opt-in level) |

### The compositor seam

`CompositorSource` is the only place a compositor is mentioned. An
implementation returns **normalised geometry** — the outputs and the visible
windows, each window already resolved to the output it lives on — and the
rule table never sees an IPC format.

| Compositor | Status | Data an implementation must supply |
|---|---|---|
| **niri** | implemented (`NiriCompositor`) | `niri msg --json outputs\|workspaces\|windows` |
| Hyprland | **not implemented** | `hyprctl monitors -j` + `hyprctl clients -j` (window → workspace → monitor) |
| Sway | **not implemented** | `swaymsg -t get_outputs` + `swaymsg -t get_tree` (window → output directly) |

Adding a compositor means implementing `CompositorSource` and nothing else:
the rules, the process scan and the pause plumbing are shared.

The niri implementation reports **only the windows on the active workspace**
of their output — a window on a hidden workspace is not on screen and must
not count as coverage.

### Reuse from `paperforge-core`

| Reused | What for |
|---|---|
| `fps_control::FpsController` | the pause seam: `pause_hard` = `SIGSTOP`, `resume_hard` = `SIGCONT` |
| `fps_control::FakeFpsController` | the recording fake the tests assert against |
| `error::{Error, Result}` | the crate-wide error type |
| `config::ConfigPaths` | the playlist directory (XDG, never hardcoded) |
| `playlist::PlaylistStore` | reading the playlists that serve an output |
| `lwe_locator::resolve()` | the wallpaper binary name to recognise in `argv[0]` |

## Configuration

Everything is read from the environment.

| Variable | Default | Meaning |
|---|---|---|
| `PAPERFORGE_GOV_MODE` | `aggressive` | how strict the "there is a game" trigger is: `aggressive` (any game app-id), `standard` (focused **or** fullscreen), `conservative` (focused **and** fullscreen) |
| `PAPERFORGE_GOV_POLL_MS` | `500` | poll period, in ms |
| `PAPERFORGE_GOV_PAUSE_ON_COMPILE` | `0` | pause every monitor while a heavy compile is running |
| `PAPERFORGE_GOV_PAUSE_ON_PRESSURE` | `0` | pause low-visibility monitors while the host is under pressure |
| `PAPERFORGE_GOV_PSI_IO_LIMIT` | `25` | PSI io `avg10` threshold, in % |
| `PAPERFORGE_GOV_PSI_CPU_LIMIT` | `50` | PSI cpu `avg10` threshold, in % |
| `PAPERFORGE_GOV_EXTREME` | `0` | the extreme-load level (pause every monitor) |
| `PAPERFORGE_GOV_RELEASE_ON_EXTREME` | `0` | extreme load → terminate the wallpaper of the covered monitors to free VRAM |
| `PAPERFORGE_GOV_PSI_IO_FULL_LIMIT` | `10` | PSI io `full` threshold, in % |
| `PAPERFORGE_GOV_PSI_CRITICAL` | `50` | PSI io critical threshold, in % |
| `PAPERFORGE_GOV_VRAM_LIMIT` | `90` | iGPU VRAM used, in % |
| `PAPERFORGE_GOV_GPU_BUSY_LIMIT` | `90` | iGPU busy, in % |
| `PAPERFORGE_GOV_EXCLUDE_APP_IDS` | `431960` | Steam AppIDs that are **not** counted as a game (CSV) |
| `PAPERFORGE_GOV_ROTATE_SCRIPT` | *(unset)* | path of the wallpaper rotation script, used by the release level |

### The excluded Steam applications

The wallpaper engine runs under Proton on Steam (app `431960`), so its
runtime matches the game patterns: the launcher helper carries
`Proton - Experimental/proton` and the wineserver carries `/bin/wine`.
Without an exclusion the governor classified **its own wallpaper** as
"a game is running" and paused every background it manages — the
governor was stopping itself.

The exclusion is by **Steam AppID**, and it propagates to the
descendants of the launcher: the wineserver hangs from the launcher and
its command line does not mention the AppID at all. The exclusion is
global to the scan — a process excluded for one output is excluded for
every output.

### Migration from the standalone binary

The daemon was a standalone binary; it is now a crate of this workspace.
The variables were renamed to the workspace prefix — and **both names
are read**: the `PAPERFORGE_GOV_` name wins, the legacy `LZT_WGOV_`
name is the fallback. A deployment that only sets the legacy name (the
host unit and the host configuration file still do) keeps its
configuration instead of silently falling back to the defaults.

| standalone | crate |
|---|---|
| `LZT_WGOV_MODE` | `PAPERFORGE_GOV_MODE` |
| `LZT_WGOV_PAUSE_ON_COMPILE` | `PAPERFORGE_GOV_PAUSE_ON_COMPILE` |
| `LZT_WGOV_PAUSE_ON_PRESSURE` | `PAPERFORGE_GOV_PAUSE_ON_PRESSURE` |
| `LZT_WGOV_PSI_IO_LIMIT` | `PAPERFORGE_GOV_PSI_IO_LIMIT` |
| `LZT_WGOV_PSI_CPU_LIMIT` | `PAPERFORGE_GOV_PSI_CPU_LIMIT` |
| `LZT_WGOV_EXTREME` | `PAPERFORGE_GOV_EXTREME` |
| `LZT_WGOV_RELEASE_ON_EXTREME` | `PAPERFORGE_GOV_RELEASE_ON_EXTREME` |
| `LZT_WGOV_PSI_IO_FULL_LIMIT` | `PAPERFORGE_GOV_PSI_IO_FULL_LIMIT` |
| `LZT_WGOV_PSI_CRITICAL` | `PAPERFORGE_GOV_PSI_CRITICAL` |
| `LZT_WGOV_VRAM_LIMIT` | `PAPERFORGE_GOV_VRAM_LIMIT` |
| `LZT_WGOV_GPU_BUSY_LIMIT` | `PAPERFORGE_GOV_GPU_BUSY_LIMIT` |
| `LZT_WGOV_POLL_MS` | `PAPERFORGE_GOV_POLL_MS` |
| *(hardcoded path)* | `PAPERFORGE_GOV_ROTATE_SCRIPT` |
| *(new)* | `PAPERFORGE_GOV_EXCLUDE_APP_IDS` |

Two defaults changed on purpose: `PAPERFORGE_GOV_EXTREME` now defaults to
`0` (on the reference host the io PSI sits at 15-40 % under normal load, so
the trigger measured a property of the machine rather than an event), and the
rotation script is no longer hardcoded — the release level stays inert until
a script is configured.

## CLI

```bash
paperforge-governor              # run the daemon
paperforge-governor --once       # evaluate once, print the decision as JSON, exit
paperforge-governor --json       # one JSON line per poll
paperforge-governor --dry-run    # never signal: print what would be done
paperforge-governor --bench [N]  # measure the cost of one poll (N iterations)
```

```bash
cargo build --release -p paperforge-governor
install -m 755 target/release/paperforge-governor ~/.local/bin/
```

```ini
# ~/.config/systemd/user/paperforge-governor.service
[Unit]
Description=Pause linux-wallpaperengine per monitor
After=graphical-session.target

[Service]
Type=simple
Environment=PAPERFORGE_GOV_MODE=aggressive
ExecStart=%h/.local/bin/paperforge-governor
Restart=on-failure
Nice=19
CPUWeight=1

[Install]
WantedBy=default.target
```

## CPU cost

The old implementation discovered processes by spawning `pgrep -f <pattern>`
**once per pattern**: 8 for games plus 41 for compilers — **49 spawns per
poll**. The new one reads `/proc` directly: no subprocess, same semantics.

Measured on the reference host (Debian 13, 3 monitors, **1 057 processes**):

| | per poll | share of one core @ 500 ms |
|---|---|---|
| before: one `pgrep -f` **per pattern** (49 spawns) | **5 354 ms** | **1 070 %** (the poll could not keep up) |
| now: one pass over `/proc` + PSI/iGPU read | **24.4 ms** | **4.9 %** |

**Method.** Both numbers were measured on the same host, back to back:

* *before* — 490 spawns (10 rounds × 49 patterns) of `pgrep -f <pattern>`
  timed with the wall clock: **53 547 ms** total ⇒ **5 354 ms per poll**,
  ~109 ms per spawn.
* *now* — `paperforge-governor --bench 50`, five runs: the median of the
  per-run medians is **24.0 ms** for the `/proc` pass and **0.42 ms** for the
  PSI + iGPU read, **24.4 ms** per poll. The p95 of the `/proc` pass is
  ~29 ms (max 44 ms under load).

The equivalence with `pgrep -f` is not asserted, it is **tested**: the
patterns are literals (no ERE metacharacters), the match runs against the
full command line with the arguments joined by a space, only processes with
the same **effective** UID are considered (as `pgrep` without `-u` does), and
the scan excludes its own PID.

## Behaviour notes

- The wallpaper engine is identified by its **argv[0]**, never by "the
  command line contains the string". A shell that merely mentions the binary
  is not a wallpaper engine — matching on "contains" used to `SIGSTOP` the
  user's own terminals.
- The compile patterns are matched **literally**. `pgrep -f` treated its
  pattern as an ERE, so `/usr/bin/g++` also matched `/usr/bin/gpg-agent`,
  `/usr/bin/ghostty` and `/usr/bin/gnome-keyring-daemon`, and `/usr/bin/c++`
  matched `/usr/bin/containerd`: the "heavy compile" rule was effectively
  always true. Literal matching fixes that.
- A wallpaper process started without `--screen-root` has no output, so it
  is never signalled: the governor cannot attribute it to a monitor.
- The release level (terminating a wallpaper) is opt-in: between the kill
  and the respawn the wallpaper override may point at a dead pid, and the
  desktop plugin can then restore **all** the wallpapers at once.
- A compositor that cannot be queried is not fatal: the cycle continues
  with an empty composition and the error is reported in the decision
  payload (`compositor_error`).

## License

MIT.
