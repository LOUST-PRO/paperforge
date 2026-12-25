//! The rule table: what the governor decides, per output.
//!
//! Everything in this module is pure: given a policy, a composition
//! snapshot, the set of live wallpaper processes and a host-load
//! sample, it produces the decision for every output. No I/O, no
//! signals — that keeps the rule table unit-testable and lets the same
//! rules run against any compositor.
//!
//! # The model: cost / opportunity, per monitor
//!
//! | Opportunity | Screen | Action |
//! |---|---|---|
//! | **0** | the monitor is fully covered by a fullscreen window | **pause** — freezing it changes nothing on screen and frees GPU/CPU |
//! | **> 0** | a terminal or a browser covers half of the monitor | **keep running** — freezing it is visible and annoying |
//!
//! The default rule is therefore "pause what nobody sees". The extra
//! rules (host pressure, heavy compilations, extreme load) are
//! **opt-in**, because they trade *visible* wallpaper for throughput.
//!
//! # Pausing
//!
//! Pausing means `SIGSTOP` to that monitor's wallpaper process: it
//! keeps the last painted frame and `SIGCONT` resumes it without a
//! flicker.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::compositor::CompositorSnapshot;
use crate::pressure::HostLoad;
use crate::proc_scan::WallpaperProc;

/// Fraction of an output that must be covered before the output is
/// considered "fully covered" (fullscreen).
pub const FULLSCREEN_RATIO: f64 = 0.98;

/// Prefix of the governor settings.
pub const GOV_ENV_PREFIX: &str = "PAPERFORGE_GOV_";

/// Prefix of the governor settings of the standalone binary.
///
/// The standalone daemon is the one the host unit and the host
/// configuration file still speak to; the crate renamed the
/// variables and kept reading the old names as a fallback, so a
/// deployment does not silently fall back to the defaults.
pub const GOV_ENV_PREFIX_LEGACY: &str = "LZT_WGOV_";

/// Steam applications that are **not** counted as a game.
///
/// The wallpaper engine itself runs under Proton on Steam (app
/// 431960): its launcher carries `Proton - Experimental/proton` and
/// its wineserver carries `/bin/wine`, so both match the game
/// patterns. Without this exclusion the governor classified its own
/// wallpaper as a game and paused every background it manages.
///
/// The exclusion is by AppID and propagates to the descendants of the
/// launcher, because the wineserver does not carry the AppID.
pub const DEFAULT_EXCLUDED_APP_IDS: &[u32] = &[431960];

/// Default poll period, in milliseconds.
pub const DEFAULT_POLL_MS: u64 = 500;

/// App-id / title markers that identify a game window.
pub const GAME_APP_ID_MARKERS: &[&str] = &[
    "steam_app",
    "gamescope",
    "wine",
    "proton",
    "lutris",
    "heroic",
    "retroarch",
    "minecraft",
];

/// How strict the "there is a game" trigger is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Any game app-id pauses the wallpaper on that output.
    #[default]
    Aggressive,
    /// A game pauses the wallpaper when it is focused **or**
    /// fullscreen.
    Standard,
    /// A game pauses the wallpaper only when it is focused **and**
    /// fullscreen.
    Conservative,
}

impl Mode {
    /// Parse a mode name (`"aggressive"`, `"standard"`,
    /// `"conservative"`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "aggressive" => Some(Mode::Aggressive),
            "standard" => Some(Mode::Standard),
            "conservative" => Some(Mode::Conservative),
            _ => None,
        }
    }

    /// The canonical name of the mode.
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Aggressive => "aggressive",
            Mode::Standard => "standard",
            Mode::Conservative => "conservative",
        }
    }
}

/// Why an output is paused (or why it is not).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The monitor is fully covered by a fullscreen window: pausing
    /// is free.
    FullscreenCover,
    /// A game was detected on this monitor.
    Game,
    /// A heavy compilation is running (opt-in rule).
    HeavyCompile,
    /// Host pressure is high and this monitor has low visibility
    /// (opt-in rule).
    PressureLowVisibility,
    /// Extreme host load: every monitor is paused so the compositor
    /// and the desktop shell keep running.
    ExtremeLoad,
}

/// Tunables of the governor. Everything has a default; the daemon
/// reads them from the environment (see [`GovernorPolicy::from_env`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GovernorPolicy {
    /// Strictness of the "there is a game" trigger.
    pub mode: Mode,
    /// Pause every monitor while a heavy compilation is running.
    /// Off by default: it sacrifices visible wallpaper.
    pub pause_on_compile: bool,
    /// Pause low-visibility monitors while the host is under
    /// pressure. Off by default.
    pub pause_on_pressure: bool,
    /// PSI io `avg10` threshold, in percent.
    pub psi_io_limit: f64,
    /// PSI cpu `avg10` threshold, in percent.
    pub psi_cpu_limit: f64,
    /// Enable the extreme-load level (pause every monitor).
    pub extreme: bool,
    /// In extreme load, kill the wallpaper of the covered monitors to
    /// free VRAM. Off by default: the desktop plugin can restore all
    /// wallpapers at once while one is missing.
    pub release_on_extreme: bool,
    /// PSI io `full` threshold, in percent.
    pub psi_io_full_limit: f64,
    /// PSI io critical threshold, in percent.
    pub psi_io_critical: f64,
    /// Integrated GPU VRAM used threshold, in percent.
    pub vram_limit: f64,
    /// Integrated GPU busy threshold, in percent.
    pub gpu_busy_limit: f64,
    /// Steam applications that are not counted as a game.
    ///
    /// See [`DEFAULT_EXCLUDED_APP_IDS`].
    pub excluded_app_ids: Vec<u32>,
}

impl Default for GovernorPolicy {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            pause_on_compile: false,
            pause_on_pressure: false,
            psi_io_limit: 25.0,
            psi_cpu_limit: 50.0,
            // The extreme level is off by default: on the reference
            // host the io PSI sits at 15-40 % under normal load, so
            // the trigger was a constant of the machine rather than
            // an event.
            extreme: false,
            release_on_extreme: false,
            psi_io_full_limit: 10.0,
            psi_io_critical: 50.0,
            vram_limit: 90.0,
            gpu_busy_limit: 90.0,
            excluded_app_ids: DEFAULT_EXCLUDED_APP_IDS.to_vec(),
        }
    }
}

impl GovernorPolicy {
    /// Read the policy from the environment.
    ///
    /// Every setting is read from `PAPERFORGE_GOV_<NAME>`. The legacy
    /// `LZT_WGOV_<NAME>` name of the standalone binary — the one the
    /// host unit and the host configuration file still speak to — is
    /// accepted as a **fallback**: the new name wins, and a setting
    /// that is in neither place keeps its default.
    ///
    /// | Variable | Legacy alias | Default |
    /// |---|---|---|
    /// | `PAPERFORGE_GOV_MODE` | `LZT_WGOV_MODE` | `aggressive` |
    /// | `PAPERFORGE_GOV_PAUSE_ON_COMPILE` | `LZT_WGOV_PAUSE_ON_COMPILE` | `0` |
    /// | `PAPERFORGE_GOV_PAUSE_ON_PRESSURE` | `LZT_WGOV_PAUSE_ON_PRESSURE` | `0` |
    /// | `PAPERFORGE_GOV_PSI_IO_LIMIT` | `LZT_WGOV_PSI_IO_LIMIT` | `25` |
    /// | `PAPERFORGE_GOV_PSI_CPU_LIMIT` | `LZT_WGOV_PSI_CPU_LIMIT` | `50` |
    /// | `PAPERFORGE_GOV_EXTREME` | `LZT_WGOV_EXTREME` | `0` |
    /// | `PAPERFORGE_GOV_RELEASE_ON_EXTREME` | `LZT_WGOV_RELEASE_ON_EXTREME` | `0` |
    /// | `PAPERFORGE_GOV_PSI_IO_FULL_LIMIT` | `LZT_WGOV_PSI_IO_FULL_LIMIT` | `10` |
    /// | `PAPERFORGE_GOV_PSI_CRITICAL` | `LZT_WGOV_PSI_CRITICAL` | `50` |
    /// | `PAPERFORGE_GOV_VRAM_LIMIT` | `LZT_WGOV_VRAM_LIMIT` | `90` |
    /// | `PAPERFORGE_GOV_GPU_BUSY_LIMIT` | `LZT_WGOV_GPU_BUSY_LIMIT` | `90` |
    /// | `PAPERFORGE_GOV_EXCLUDE_APP_IDS` | `LZT_WGOV_EXCLUDE_APP_IDS` | `431960` |
    /// | `PAPERFORGE_GOV_POLL_MS` | `LZT_WGOV_POLL_MS` | `500` |
    pub fn from_env() -> Self {
        Self::from_source(&|name| std::env::var(name).ok())
    }

    /// Read the policy from an arbitrary environment source.
    ///
    /// The source is a function from a variable name to its value.
    /// The tests use it to exercise the legacy aliases without
    /// touching the process environment, which every test of the
    /// binary shares.
    pub fn from_source(source: &dyn Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        GovernorPolicy {
            mode: gov_var(source, "MODE")
                .and_then(|v| Mode::parse(&v))
                .unwrap_or(defaults.mode),
            pause_on_compile: gov_bool(source, "PAUSE_ON_COMPILE", defaults.pause_on_compile),
            pause_on_pressure: gov_bool(source, "PAUSE_ON_PRESSURE", defaults.pause_on_pressure),
            psi_io_limit: gov_f64(source, "PSI_IO_LIMIT", defaults.psi_io_limit),
            psi_cpu_limit: gov_f64(source, "PSI_CPU_LIMIT", defaults.psi_cpu_limit),
            extreme: gov_bool(source, "EXTREME", defaults.extreme),
            release_on_extreme: gov_bool(source, "RELEASE_ON_EXTREME", defaults.release_on_extreme),
            psi_io_full_limit: gov_f64(source, "PSI_IO_FULL_LIMIT", defaults.psi_io_full_limit),
            psi_io_critical: gov_f64(source, "PSI_CRITICAL", defaults.psi_io_critical),
            vram_limit: gov_f64(source, "VRAM_LIMIT", defaults.vram_limit),
            gpu_busy_limit: gov_f64(source, "GPU_BUSY_LIMIT", defaults.gpu_busy_limit),
            excluded_app_ids: gov_app_ids(source),
        }
    }
}

/// Read a governor setting: the `PAPERFORGE_GOV_` name wins, the
/// legacy `LZT_WGOV_` name is the fallback.
pub fn gov_var(source: &dyn Fn(&str) -> Option<String>, suffix: &str) -> Option<String> {
    source(&format!("{GOV_ENV_PREFIX}{suffix}"))
        .or_else(|| source(&format!("{GOV_ENV_PREFIX_LEGACY}{suffix}")))
}

fn gov_bool(source: &dyn Fn(&str) -> Option<String>, suffix: &str, default: bool) -> bool {
    match gov_var(source, suffix) {
        Some(value) => value == "1" || value.eq_ignore_ascii_case("true"),
        None => default,
    }
}

fn gov_f64(source: &dyn Fn(&str) -> Option<String>, suffix: &str, default: f64) -> f64 {
    gov_var(source, suffix)
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(default)
}

/// The Steam applications excluded from the game trigger.
///
/// A list that holds no valid AppID falls back to
/// [`DEFAULT_EXCLUDED_APP_IDS`]: a typo in the configuration must not
/// silently re-enable the self-pause of the wallpaper.
fn gov_app_ids(source: &dyn Fn(&str) -> Option<String>) -> Vec<u32> {
    match gov_var(source, "EXCLUDE_APP_IDS") {
        Some(raw) => {
            let parsed = parse_app_ids(&raw);
            if parsed.is_empty() {
                DEFAULT_EXCLUDED_APP_IDS.to_vec()
            } else {
                parsed
            }
        }
        None => DEFAULT_EXCLUDED_APP_IDS.to_vec(),
    }
}

/// Parse a CSV of Steam AppIDs (`"431960,1091500"`).
///
/// The entries that are not numbers are ignored.
pub fn parse_app_ids(value: &str) -> Vec<u32> {
    value
        .split(',')
        .filter_map(|part| part.trim().parse::<u32>().ok())
        .collect()
}

/// Read the poll period from an environment source.
///
/// The legacy `LZT_WGOV_POLL_MS` is the fallback of
/// `PAPERFORGE_GOV_POLL_MS`: the host configuration file sets the
/// legacy name, and a deployment that ignored it would fall back to
/// the default period — the regression the host configuration file
/// documents as fixed.
pub fn poll_ms_from_source(source: &dyn Fn(&str) -> Option<String>) -> u64 {
    gov_var(source, "POLL_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_POLL_MS)
}

/// Read the poll period from the process environment.
pub fn poll_ms_from_env() -> u64 {
    poll_ms_from_source(&|name| std::env::var(name).ok())
}

/// Composition state of one output, as seen by the rule table.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputState {
    /// Output name.
    pub name: String,
    /// Logical width in pixels.
    pub width: f64,
    /// Logical height in pixels.
    pub height: f64,
    /// Fraction of the output covered by the largest visible window
    /// (0..=1).
    pub covered_ratio: f64,
    /// Whether a window on this output has keyboard focus.
    pub focused: bool,
    /// Whether a game window is on this output (mode-dependent).
    pub game_window: bool,
    /// Whether the output is fully covered.
    pub fullscreen: bool,
}

/// The decision taken for one output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputDecision {
    /// Output the decision applies to.
    pub output: String,
    /// PID of the wallpaper process for that output.
    pub pid: i32,
    /// Fraction of the output covered by the largest window, rounded
    /// to three decimals.
    pub covered_ratio: f64,
    /// Whether the output has keyboard focus.
    pub focused: bool,
    /// Whether the wallpaper must be paused.
    pub pause: bool,
    /// Why. Empty when the wallpaper keeps running.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<Reason>,
}

/// The full result of one evaluation cycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evaluation {
    /// One decision per live wallpaper process.
    pub decisions: Vec<OutputDecision>,
    /// A game was detected as a process (no Wayland window).
    pub game_process: bool,
    /// A heavy compilation was detected.
    pub heavy_compile: bool,
    /// PSI io `avg10`, in percent.
    pub psi_io: f64,
    /// PSI cpu `avg10`, in percent.
    pub psi_cpu: f64,
    /// PSI io `full` `avg10`, in percent.
    pub psi_io_full: f64,
    /// Integrated GPU VRAM used, in percent.
    pub vram_pct: f64,
    /// Integrated GPU busy, in percent.
    pub gpu_busy: f64,
    /// The extreme-load level triggered.
    pub extreme: bool,
    /// Set when the compositor could not be queried: the decision
    /// then assumes nothing is on screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compositor_error: Option<String>,
}

/// Does this app-id / title look like a game?
pub fn is_game_app(app_id: &str, title: &str) -> bool {
    GAME_APP_ID_MARKERS.iter().any(|m| contains_ci(app_id, m)) || contains_ci(title, "steam")
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Does a game window trigger a pause, given the mode?
///
/// | Mode | Trigger |
/// |---|---|
/// | aggressive | the window is a game, whatever its focus state |
/// | standard | the window is a game **and** (focused **or** fullscreen) |
/// | conservative | the window is a game **and** focused **and** fullscreen |
pub fn game_triggers_pause(
    app_id: &str,
    title: &str,
    focused: bool,
    fullscreen: bool,
    mode: Mode,
) -> bool {
    if !is_game_app(app_id, title) {
        return false;
    }
    match mode {
        Mode::Aggressive => true,
        Mode::Standard => focused || fullscreen,
        Mode::Conservative => focused && fullscreen,
    }
}

/// Compute the composition state of every output in the snapshot.
///
/// Only windows reported by the compositor (i.e. visible ones) count
/// towards coverage.
pub fn composition_states(snapshot: &CompositorSnapshot, mode: Mode) -> Vec<OutputState> {
    let mut states: Vec<OutputState> = snapshot
        .outputs
        .iter()
        .map(|o| OutputState {
            name: o.name.clone(),
            width: o.width,
            height: o.height,
            covered_ratio: 0.0,
            focused: false,
            game_window: false,
            fullscreen: false,
        })
        .collect();
    let index: HashMap<String, usize> = states
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.clone(), i))
        .collect();

    for window in &snapshot.windows {
        let Some(output_name) = window.output.as_deref() else {
            continue;
        };
        let Some(&idx) = index.get(output_name) else {
            continue;
        };
        let state = &mut states[idx];
        let Some((tile_w, tile_h)) = window.tile_size else {
            continue;
        };
        let window_ratio = coverage_ratio(state.width, state.height, tile_w, tile_h);
        if window_ratio > state.covered_ratio {
            state.covered_ratio = window_ratio;
        }
        if window.focused {
            state.focused = true;
        }
        let window_fullscreen = window_ratio >= FULLSCREEN_RATIO;
        let app_id = window.app_id.as_deref().unwrap_or("");
        let title = window.title.as_deref().unwrap_or("");
        if game_triggers_pause(app_id, title, window.focused, window_fullscreen, mode) {
            state.game_window = true;
        }
    }

    for state in states.iter_mut() {
        state.fullscreen = state.covered_ratio >= FULLSCREEN_RATIO;
    }
    states
}

/// Fraction of an output covered by a window of the given size.
fn coverage_ratio(output_w: f64, output_h: f64, window_w: f64, window_h: f64) -> f64 {
    if output_w <= 0.0 || output_h <= 0.0 {
        return 0.0;
    }
    ((window_w * window_h) / (output_w * output_h)).clamp(0.0, 1.0)
}

/// Evaluate the rules for every live wallpaper process.
///
/// `wallpapers` are the live wallpaper processes found by the process
/// scan; each one is matched to its output by name. An output the
/// compositor does not know about is treated as uncovered and
/// unfocused.
pub fn decide(
    policy: &GovernorPolicy,
    states: &[OutputState],
    wallpapers: &[WallpaperProc],
    host: &HostLoad,
    game_process: bool,
    heavy_compile: bool,
) -> Evaluation {
    let pressure = host.psi_io >= policy.psi_io_limit || host.psi_cpu >= policy.psi_cpu_limit;

    // The extreme level needs a signal that is an *event*, not a
    // constant of the machine:
    //  - io `some` critical  => sustained I/O (the keyboard-lag symptom)
    //  - io `full` high      => the whole system stopped at once
    //  - VRAM at the limit together with pressure => the next buffer
    //    request enters reclaim, blocks in `D`, and the compositor
    //    starts answering input late. VRAM alone does not trigger it:
    //    on the reference host VRAM is chronically high (Chrome + 3
    //    wallpapers + the shell ≈ 92 % of the carveout).
    //  - GPU busy at the limit together with VRAM at the limit => the
    //    GPU is saturated and has no memory left to render with.
    let extreme = policy.extreme
        && (host.psi_io >= policy.psi_io_critical
            || host.psi_io_full >= policy.psi_io_full_limit
            || (host.vram_pct >= policy.vram_limit && pressure)
            || (host.gpu_busy >= policy.gpu_busy_limit && host.vram_pct >= policy.vram_limit));

    let by_name: HashMap<&str, &OutputState> =
        states.iter().map(|s| (s.name.as_str(), s)).collect();

    let mut decisions = Vec::with_capacity(wallpapers.len());
    for wallpaper in wallpapers {
        let state = by_name.get(wallpaper.output.as_str()).copied();
        let covered_ratio = state.map(|s| s.covered_ratio).unwrap_or(0.0);
        let focused = state.map(|s| s.focused).unwrap_or(false);
        let fullscreen = state.map(|s| s.fullscreen).unwrap_or(false);
        let game_here = state.map(|s| s.game_window).unwrap_or(false);

        let mut reasons: Vec<Reason> = Vec::new();

        // Rule 1 (free): nobody can see this wallpaper.
        if fullscreen {
            reasons.push(Reason::FullscreenCover);
        }
        // Rule 2: a game on this monitor.
        if game_here {
            reasons.push(Reason::Game);
        }
        // Rule 3 (opt-in): a heavy compilation -> every monitor.
        if policy.pause_on_compile && heavy_compile {
            reasons.push(Reason::HeavyCompile);
        }
        // Rule 4 (opt-in): host pressure + low visibility here.
        if policy.pause_on_pressure && pressure {
            let low_visibility = covered_ratio >= 0.8 || (!focused && covered_ratio >= 0.5);
            if low_visibility {
                reasons.push(Reason::PressureLowVisibility);
            }
        }
        // Rule 5: a game detected as a process (no window) -> every
        // monitor that does not already report a game.
        if game_process && !game_here {
            reasons.push(Reason::Game);
        }
        // Rule 6: extreme load -> every monitor, so the compositor and
        // the desktop shell (the first things to fall over) survive.
        if extreme {
            reasons.push(Reason::ExtremeLoad);
        }

        decisions.push(OutputDecision {
            output: wallpaper.output.clone(),
            pid: wallpaper.pid,
            covered_ratio: (covered_ratio * 1000.0).round() / 1000.0,
            focused,
            pause: !reasons.is_empty(),
            reasons,
        });
    }

    Evaluation {
        decisions,
        game_process,
        heavy_compile,
        psi_io: host.psi_io,
        psi_cpu: host.psi_cpu,
        psi_io_full: host.psi_io_full,
        vram_pct: host.vram_pct,
        gpu_busy: host.gpu_busy,
        extreme,
        compositor_error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compositor::{OutputGeometry, WindowGeometry};

    fn output(name: &str, width: f64, height: f64) -> OutputGeometry {
        OutputGeometry {
            name: name.to_string(),
            width,
            height,
        }
    }

    fn window(
        output_name: Option<&str>,
        app_id: Option<&str>,
        title: Option<&str>,
        focused: bool,
        size: Option<(f64, f64)>,
    ) -> WindowGeometry {
        WindowGeometry {
            output: output_name.map(str::to_string),
            app_id: app_id.map(str::to_string),
            title: title.map(str::to_string),
            focused,
            tile_size: size,
        }
    }

    fn wallpaper(pid: i32, output_name: &str) -> WallpaperProc {
        WallpaperProc {
            pid,
            output: output_name.to_string(),
        }
    }

    fn idle_host() -> HostLoad {
        HostLoad::default()
    }

    /// A fully covered output is paused: freezing it changes nothing
    /// on screen.
    #[test]
    fn fully_covered_output_is_paused() {
        let snapshot = CompositorSnapshot {
            outputs: vec![output("DP-1", 1920.0, 1080.0)],
            windows: vec![window(
                Some("DP-1"),
                Some("foot"),
                Some("terminal"),
                false,
                Some((1920.0, 1080.0)),
            )],
        };
        let states = composition_states(&snapshot, Mode::Aggressive);
        assert!(states[0].fullscreen);
        assert_eq!(states[0].covered_ratio, 1.0);

        let evaluation = decide(
            &GovernorPolicy::default(),
            &states,
            &[wallpaper(10, "DP-1")],
            &idle_host(),
            false,
            false,
        );
        assert!(evaluation.decisions[0].pause);
        assert_eq!(
            evaluation.decisions[0].reasons,
            vec![Reason::FullscreenCover]
        );
    }

    /// A half-covered output keeps running: the wallpaper is visible.
    #[test]
    fn partially_covered_output_keeps_running() {
        let snapshot = CompositorSnapshot {
            outputs: vec![output("DP-1", 1920.0, 1080.0)],
            windows: vec![window(
                Some("DP-1"),
                Some("foot"),
                Some("terminal"),
                false,
                Some((960.0, 1080.0)),
            )],
        };
        let states = composition_states(&snapshot, Mode::Aggressive);
        let evaluation = decide(
            &GovernorPolicy::default(),
            &states,
            &[wallpaper(10, "DP-1")],
            &idle_host(),
            false,
            false,
        );
        assert!(!evaluation.decisions[0].pause);
        assert!(evaluation.decisions[0].reasons.is_empty());
    }

    /// A game window pauses its own monitor — and only its own
    /// monitor. A game on DP-1 must not freeze the wallpaper of
    /// eDP-1, where the wallpaper is visible.
    #[test]
    fn game_pauses_only_its_own_output() {
        let snapshot = CompositorSnapshot {
            outputs: vec![
                output("DP-1", 1920.0, 1080.0),
                output("eDP-1", 1920.0, 1080.0),
            ],
            windows: vec![window(
                Some("DP-1"),
                Some("steam_app_1623730"),
                Some("Pal"),
                true,
                Some((1920.0, 1080.0)),
            )],
        };
        let states = composition_states(&snapshot, Mode::Aggressive);
        let evaluation = decide(
            &GovernorPolicy::default(),
            &states,
            &[wallpaper(10, "DP-1"), wallpaper(11, "eDP-1")],
            &idle_host(),
            false,
            false,
        );
        let dp1 = evaluation
            .decisions
            .iter()
            .find(|d| d.output == "DP-1")
            .unwrap();
        let edp1 = evaluation
            .decisions
            .iter()
            .find(|d| d.output == "eDP-1")
            .unwrap();
        assert!(dp1.pause);
        assert!(dp1.reasons.contains(&Reason::Game));
        assert!(!edp1.pause);
    }

    /// The mode changes how strict the game trigger is: an unfocused
    /// game window pauses in aggressive mode but not in conservative
    /// mode.
    #[test]
    fn mode_changes_the_game_trigger() {
        let snapshot = CompositorSnapshot {
            outputs: vec![output("DP-1", 1920.0, 1080.0)],
            windows: vec![window(
                Some("DP-1"),
                Some("steam_app_1"),
                Some("Game"),
                false,
                Some((100.0, 100.0)),
            )],
        };

        let aggressive = composition_states(&snapshot, Mode::Aggressive);
        assert!(aggressive[0].game_window);

        let standard = composition_states(&snapshot, Mode::Standard);
        assert!(!standard[0].game_window, "not focused and not fullscreen");

        let conservative = composition_states(&snapshot, Mode::Conservative);
        assert!(!conservative[0].game_window);
    }

    /// A focused game window counts in standard mode; in conservative
    /// mode the window must also be fullscreen.
    #[test]
    fn focused_game_window_counts_in_every_mode() {
        let snapshot = CompositorSnapshot {
            outputs: vec![output("DP-1", 1920.0, 1080.0)],
            windows: vec![window(
                Some("DP-1"),
                Some("steam_app_1"),
                Some("Game"),
                true,
                Some((1920.0, 1080.0)),
            )],
        };
        for mode in [Mode::Aggressive, Mode::Standard, Mode::Conservative] {
            let states = composition_states(&snapshot, mode);
            assert!(states[0].game_window, "mode {mode:?}");
        }
    }

    /// A focused game window that is *not* fullscreen does not count
    /// in conservative mode.
    #[test]
    fn focused_but_not_fullscreen_game_is_not_conservative() {
        let snapshot = CompositorSnapshot {
            outputs: vec![output("DP-1", 1920.0, 1080.0)],
            windows: vec![window(
                Some("DP-1"),
                Some("steam_app_1"),
                Some("Game"),
                true,
                Some((100.0, 100.0)),
            )],
        };
        let states = composition_states(&snapshot, Mode::Conservative);
        assert!(!states[0].game_window);
        let states = composition_states(&snapshot, Mode::Standard);
        assert!(states[0].game_window);
    }

    /// The heavy-compile rule is opt-in: off by default, on when the
    /// policy says so, and it applies to every monitor.
    #[test]
    fn heavy_compile_is_opt_in_and_global() {
        let snapshot = CompositorSnapshot {
            outputs: vec![
                output("DP-1", 1920.0, 1080.0),
                output("eDP-1", 1920.0, 1080.0),
            ],
            windows: vec![],
        };
        let states = composition_states(&snapshot, Mode::Aggressive);

        let mut policy = GovernorPolicy::default();
        let off = decide(
            &policy,
            &states,
            &[wallpaper(10, "DP-1"), wallpaper(11, "eDP-1")],
            &idle_host(),
            false,
            true,
        );
        assert!(off.decisions.iter().all(|d| !d.pause));

        policy.pause_on_compile = true;
        let on = decide(
            &policy,
            &states,
            &[wallpaper(10, "DP-1"), wallpaper(11, "eDP-1")],
            &idle_host(),
            false,
            true,
        );
        assert!(on.decisions.iter().all(|d| d.pause));
        assert!(on
            .decisions
            .iter()
            .all(|d| d.reasons.contains(&Reason::HeavyCompile)));
    }

    /// The pressure rule is opt-in and only fires on low-visibility
    /// monitors.
    #[test]
    fn pressure_rule_is_opt_in_and_needs_low_visibility() {
        // The window covers 92 % of the output: high enough to count
        // as low visibility, short of the 98 % that makes it
        // fullscreen (so the free rule does not fire on its own).
        let snapshot = CompositorSnapshot {
            outputs: vec![output("DP-1", 1920.0, 1080.0)],
            windows: vec![window(
                Some("DP-1"),
                Some("foot"),
                Some("terminal"),
                false,
                Some((1920.0, 1000.0)),
            )],
        };
        let states = composition_states(&snapshot, Mode::Aggressive);
        assert!(!states[0].fullscreen);
        assert!(states[0].covered_ratio >= 0.8);

        let mut policy = GovernorPolicy::default();
        let host = HostLoad {
            psi_io: 90.0,
            ..HostLoad::default()
        };

        let off = decide(
            &policy,
            &states,
            &[wallpaper(10, "DP-1")],
            &host,
            false,
            false,
        );
        assert!(!off.decisions[0].pause);

        policy.pause_on_pressure = true;
        let on = decide(
            &policy,
            &states,
            &[wallpaper(10, "DP-1")],
            &host,
            false,
            false,
        );
        assert!(on.decisions[0].pause);
        assert!(on.decisions[0]
            .reasons
            .contains(&Reason::PressureLowVisibility));
    }

    /// A game with no Wayland window (Steam, Proton, gamescope)
    /// pauses every monitor.
    #[test]
    fn game_process_pauses_every_output() {
        let snapshot = CompositorSnapshot {
            outputs: vec![
                output("DP-1", 1920.0, 1080.0),
                output("eDP-1", 1920.0, 1080.0),
            ],
            windows: vec![],
        };
        let states = composition_states(&snapshot, Mode::Aggressive);
        let evaluation = decide(
            &GovernorPolicy::default(),
            &states,
            &[wallpaper(10, "DP-1"), wallpaper(11, "eDP-1")],
            &idle_host(),
            true,
            false,
        );
        assert!(evaluation.decisions.iter().all(|d| d.pause));
        assert!(evaluation
            .decisions
            .iter()
            .all(|d| d.reasons.contains(&Reason::Game)));
    }

    /// The extreme level is opt-in and, when on, pauses every monitor.
    #[test]
    fn extreme_load_is_opt_in_and_global() {
        let snapshot = CompositorSnapshot {
            outputs: vec![output("DP-1", 1920.0, 1080.0)],
            windows: vec![],
        };
        let states = composition_states(&snapshot, Mode::Aggressive);
        let host = HostLoad {
            psi_io: 95.0,
            ..HostLoad::default()
        };
        let mut policy = GovernorPolicy::default();

        let off = decide(
            &policy,
            &states,
            &[wallpaper(10, "DP-1")],
            &host,
            false,
            false,
        );
        assert!(!off.extreme);
        assert!(!off.decisions[0].pause);

        policy.extreme = true;
        let on = decide(
            &policy,
            &states,
            &[wallpaper(10, "DP-1")],
            &host,
            false,
            false,
        );
        assert!(on.extreme);
        assert!(on.decisions[0].pause);
        assert!(on.decisions[0].reasons.contains(&Reason::ExtremeLoad));
    }

    /// A wallpaper whose output the compositor does not know about is
    /// treated as uncovered: no accidental pause.
    #[test]
    fn unknown_output_is_not_paused() {
        let snapshot = CompositorSnapshot {
            outputs: vec![output("DP-1", 1920.0, 1080.0)],
            windows: vec![],
        };
        let states = composition_states(&snapshot, Mode::Aggressive);
        let evaluation = decide(
            &GovernorPolicy::default(),
            &states,
            &[wallpaper(10, "HDMI-A-9")],
            &idle_host(),
            false,
            false,
        );
        assert!(!evaluation.decisions[0].pause);
        assert_eq!(evaluation.decisions[0].covered_ratio, 0.0);
    }

    /// The game markers are matched case-insensitively, and the
    /// "steam" title marker works too.
    #[test]
    fn game_markers_are_case_insensitive() {
        assert!(is_game_app("STEAM_APP_1234", ""));
        assert!(is_game_app("", "Steam - The Game"));
        assert!(is_game_app("heroic", ""));
        assert!(!is_game_app("foot", "zsh"));
    }

    /// An environment source backed by a map, so a test can set a
    /// variable without touching the process environment (which every
    /// test of the binary shares).
    fn source(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        move |name: &str| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    /// The legacy names of the standalone binary are read: the host
    /// unit and the host configuration file still speak to them, and
    /// a deployment that ignored them would silently fall back to the
    /// defaults.
    #[test]
    fn the_legacy_names_are_read() {
        let policy = GovernorPolicy::from_source(&source(&[
            ("LZT_WGOV_MODE", "standard"),
            ("LZT_WGOV_PAUSE_ON_COMPILE", "1"),
            ("LZT_WGOV_PAUSE_ON_PRESSURE", "1"),
            ("LZT_WGOV_PSI_IO_LIMIT", "11"),
            ("LZT_WGOV_PSI_CPU_LIMIT", "12"),
            ("LZT_WGOV_EXTREME", "1"),
            ("LZT_WGOV_RELEASE_ON_EXTREME", "1"),
            ("LZT_WGOV_PSI_IO_FULL_LIMIT", "13"),
            ("LZT_WGOV_PSI_CRITICAL", "14"),
            ("LZT_WGOV_VRAM_LIMIT", "15"),
            ("LZT_WGOV_GPU_BUSY_LIMIT", "16"),
        ]));
        assert_eq!(policy.mode, Mode::Standard);
        assert!(policy.pause_on_compile);
        assert!(policy.pause_on_pressure);
        assert_eq!(policy.psi_io_limit, 11.0);
        assert_eq!(policy.psi_cpu_limit, 12.0);
        assert!(policy.extreme);
        assert!(policy.release_on_extreme);
        assert_eq!(policy.psi_io_full_limit, 13.0);
        assert_eq!(policy.psi_io_critical, 14.0);
        assert_eq!(policy.vram_limit, 15.0);
        assert_eq!(policy.gpu_busy_limit, 16.0);
    }

    /// The new name wins over the legacy one.
    #[test]
    fn the_new_name_wins_over_the_legacy_one() {
        let policy = GovernorPolicy::from_source(&source(&[
            ("PAPERFORGE_GOV_MODE", "conservative"),
            ("LZT_WGOV_MODE", "standard"),
        ]));
        assert_eq!(policy.mode, Mode::Conservative);
    }

    /// A setting that is in neither place keeps its default.
    #[test]
    fn an_unset_setting_keeps_its_default() {
        let policy = GovernorPolicy::from_source(&source(&[]));
        assert_eq!(policy.mode, Mode::Aggressive);
        assert!(!policy.pause_on_compile);
        assert_eq!(policy.psi_io_limit, 25.0);
    }

    /// The excluded Steam applications are configurable, and the
    /// default is the wallpaper engine.
    #[test]
    fn the_excluded_app_ids_are_configurable() {
        let defaults = GovernorPolicy::from_source(&source(&[]));
        assert_eq!(defaults.excluded_app_ids, vec![431960]);

        let policy =
            GovernorPolicy::from_source(&source(&[("PAPERFORGE_GOV_EXCLUDE_APP_IDS", "123, 456")]));
        assert_eq!(policy.excluded_app_ids, vec![123, 456]);

        // The legacy name works too.
        let policy = GovernorPolicy::from_source(&source(&[("LZT_WGOV_EXCLUDE_APP_IDS", "789")]));
        assert_eq!(policy.excluded_app_ids, vec![789]);

        // A list with no valid AppID falls back to the default: a
        // typo must not re-enable the self-pause of the wallpaper.
        let policy =
            GovernorPolicy::from_source(&source(&[("PAPERFORGE_GOV_EXCLUDE_APP_IDS", "nonsense")]));
        assert_eq!(policy.excluded_app_ids, vec![431960]);
    }

    /// The poll period reads the legacy name, and the new name wins.
    #[test]
    fn the_poll_period_reads_the_legacy_name() {
        assert_eq!(poll_ms_from_source(&source(&[])), DEFAULT_POLL_MS);
        assert_eq!(
            poll_ms_from_source(&source(&[("LZT_WGOV_POLL_MS", "2000")])),
            2000
        );
        assert_eq!(
            poll_ms_from_source(&source(&[
                ("PAPERFORGE_GOV_POLL_MS", "3000"),
                ("LZT_WGOV_POLL_MS", "2000"),
            ])),
            3000
        );
        // A value that is not a number falls back to the default.
        assert_eq!(
            poll_ms_from_source(&source(&[("LZT_WGOV_POLL_MS", "soon")])),
            DEFAULT_POLL_MS
        );
    }

    /// The AppID list is a CSV of integers.
    #[test]
    fn app_ids_are_parsed_from_a_csv() {
        assert_eq!(parse_app_ids("431960"), vec![431960]);
        assert_eq!(parse_app_ids("1,2,3"), vec![1, 2, 3]);
        assert_eq!(parse_app_ids(" 10 , 20 "), vec![10, 20]);
        assert_eq!(parse_app_ids("10,nope,20"), vec![10, 20]);
        assert!(parse_app_ids("").is_empty());
    }
}
