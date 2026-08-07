# paperforge-fallback

Companion binary for the placeholder renderer. `paperforge-core` spawns it
during the LWE startup window (200–800 ms) so the operator never sees the
grey layer-shell surface before `linux-wallpaperengine` paints the first
frame.

## Protocol

```
daemon ──spawn──▶ paperforge-fallback ──(renders)──▶ compositor
  │                        │
  │                        └── waits for SIGUSR1 ("LWE is ready")
  └── SIGUSR1 after the configured ready timeout
```

The binary renders **once** and then blocks in `sigwait` until it receives
`SIGUSR1` (release) or `SIGTERM` (cancel). It exits `0` on a clean release.

## Usage

```
paperforge-fallback --output <OUTPUT> [--color <HEX>]
                    [--render-command "<CMD>"]
                    [--ready-timeout-ms <MS>]
```

| Flag | Meaning |
|---|---|
| `--output` | Wayland output name (`DP-1`, `eDP-1`, …). Used to name the artefact and to pick the last-frame file. |
| `--color` | Solid colour to paint, as `#rrggbb`. |
| `--render-command` | Shell-out that does the actual Wayland work. Any tool on `PATH` works (`wlr-renderer`, `grim`, …). |
| `--ready-timeout-ms` | How long the daemon waits before sending `SIGUSR1`. |

Omitting `--render-command` is intentionally a **no-op**: the binary stays
alive holding the placeholder lifecycle, but paints nothing. That keeps the
spawn/release handshake testable on a headless host.

## Why a shell-out and not a `wayland-client` binding

Binding `wayland-client` here would pull the Wayland stack into the daemon's
dependency surface and force every build target to carry the protocol
libraries. The shell-out keeps the crate flat: the operator plugs in the
tool they already trust, and the core crate's Wayland surface stays at zero
dependencies.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Released via `SIGUSR1`, or cancelled via `SIGTERM`. |
| `1` | Argument error, render-command failure, or signal-handler error. |

## State of the wiring

The orchestration lives in `paperforge-core::placeholder`
(`PlaceholderConfig`, `spawn_placeholder`, the release task) and the daemon
calls it from `LweBackendOps::set_with_pid` when a placeholder config is
present. `LweBackendOps::with_placeholder` and `set_placeholder_config` are
the entry points; **no production configuration path sets them yet**, so the
feature is inert until that wiring lands. The default config is
`Mode::SolidColor`, and a missing or broken fallback binary degrades to a
logged warning — it never blocks wallpaper assignment.
