//! `paperforge-governor`
//!
//! Pause the wallpaper nobody is looking at — and keep the one they
//! are.
//!
//! `linux-wallpaperengine` runs **one process per monitor**
//! (`--screen-root <output>`). Three animated wallpapers at 30 FPS
//! cost real GPU time and VRAM on a laptop whose battery is already
//! complaining. This governor watches what is actually on screen and
//! pauses the wallpapers that nobody is looking at.
//!
//! # The model: cost / opportunity, per monitor
//!
//! | Opportunity | Screen | Action |
//! |---|---|---|
//! | **0** | the monitor is fully covered by a fullscreen window | **pause.** Freezing it changes nothing on screen and frees GPU/CPU. |
//! | **> 0** | a terminal or a browser covers half of the monitor | **keep running.** Freezing it is visible and annoying. |
//!
//! The default rule is therefore *pause what nobody sees*. The extra
//! rules (host pressure, heavy compilations, extreme load) are
//! **opt-in**, because they trade *visible* wallpaper for throughput.
//!
//! Pausing means `SIGSTOP` to that monitor's wallpaper process: it
//! keeps the last painted frame, and `SIGCONT` resumes it without a
//! flicker.
//!
//! # Why per monitor
//!
//! An earlier design paused *every* wallpaper as soon as it saw a
//! game, no matter which monitor was being watched: a fullscreen game
//! on the external display also froze the laptop panel, where the
//! wallpaper *was* visible.
//!
//! # Architecture
//!
//! ```text
//!   CompositorSource ──▶ composition_states ──┐
//!   (niri today)         (pure, in policy)    │
//!                                              ├──▶ decide ──▶ OutputDecision
//!   proc_scan (one /proc pass) ──▶ wallpapers ─┘      │
//!                                                     ▼
//!                                          FpsController (SIGSTOP/SIGCONT)
//! ```
//!
//! * [`compositor`] — the **seam**. A compositor implementation
//!   returns normalised geometry; the rules never see a compositor's
//!   IPC format. niri is implemented; Hyprland and Sway are not (see
//!   the README).
//! * [`proc_scan`] — one pass over `/proc` per poll. No `pgrep`, no
//!   `ps`, no subprocess at all.
//! * [`policy`] — the rule table. Pure functions, fully unit-tested.
//! * [`pressure`] — PSI and iGPU VRAM, read from procfs and sysfs.
//! * [`controller`] — applies a decision through
//!   [`paperforge_core::fps_control::FpsController`], the trait the
//!   rest of paperforge already uses to pause a wallpaper.
//! * [`governor`] — one cycle: gather, decide, apply.
//!
//! License: MIT.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod compositor;
pub mod controller;
pub mod governor;
pub mod policy;
pub mod pressure;
pub mod proc_scan;
pub mod respawn;

pub use compositor::{
    CompositorSnapshot, CompositorSource, NiriCompositor, OutputGeometry, WindowGeometry,
};
pub use controller::{PidResolver, SignalController, SnapshotPidResolver};
pub use governor::{Governor, PauseState};
pub use policy::{
    composition_states, decide, game_triggers_pause, is_game_app, poll_ms_from_env, Evaluation,
    GovernorPolicy, Mode, OutputDecision, OutputState, Reason, DEFAULT_EXCLUDED_APP_IDS,
    DEFAULT_POLL_MS,
};
pub use pressure::{igpu_stats, psi_avg10, read_host_load, HostLoad};
pub use proc_scan::{
    default_wallpaper_names, scan, scan_with_exclusions, ProcSnapshot, WallpaperProc,
};
pub use respawn::{RotateScriptRespawner, WallpaperRespawner};

/// Crate version (matches `Cargo.toml` workspace version).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Crate name.
pub const NAME: &str = "paperforge-governor";
