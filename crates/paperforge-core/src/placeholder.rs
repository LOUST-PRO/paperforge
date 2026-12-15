//! Placeholder renderer orchestration — covers the LWE startup window
//! with a static colour or last-frame image so the operator never
//! sees a grey layer-shell surface.
//!
//! # Why
//!
//! `linux-wallpaperengine` (LWE) takes 200-500ms to surface-ready
//! after spawn: it has to ack the layer-shell protocol, initialise
//! WebGL, and load the workshop scene. During that window the
//! compositor (niri, Hyprland, Sway) shows the layer-shell
//! background — typically grey. The placeholder sits in front
//! until LWE is ready, then releases via `SIGUSR1`.
//!
//! # Design
//!
//! The actual Wayland work is delegated to a separate binary,
//! `paperforge-fallback`. This module owns:
//!
//! - The [`PlaceholderConfig`] (mode + colour + timeout) — purely
//!   configuration, no I/O.
//! - The [`PlaceholderRenderer`] trait + a default
//!   [`SolidColorPlaceholder`] impl that decides what payload to
//!   pass to the binary (colour or last-frame image path).
//! - The [`spawn_placeholder`] helper that does the orchestration:
//!   forks the binary, schedules a timeout to send `SIGUSR1`,
//!   returns a [`PlaceholderHandle`] the daemon can keep alongside
//!   the LWE pid.
//!
//! The binary is treated as a black box. This keeps the core crate's
//! Wayland dependency surface flat (no `wayland-client` dep) and
//! makes the orchestration unit-testable without a compositor.
//!
//! # Mode semantics
//!
//! - `Mode::None`: feature off. `spawn_placeholder` returns `None`
//!   and the daemon proceeds straight to LWE.
//! - `Mode::SolidColor`: spawns `paperforge-fallback` with
//!   `--color <hex>` from `fallback_color`.
//! - `Mode::LastFrame`: scans the configured search paths (the
//!   existing `Config::fallback.search_paths`) for a `last-frame-<OUTPUT>.png`
//!   file. If found, spawns with `--image <path>`; if missing,
//!   falls back to solid colour with a tracing warn.
//!
//! # Race conditions
//!
//! If LWE finishes setup before the timeout fires, the daemon
//! sends `SIGUSR1` early — `paperforge-fallback` exits cleanly. If
//! the timeout fires before LWE is ready, the daemon still sends
//! `SIGUSR1` (degraded mode); LWE eventually paints over the
//! compositor's default background.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::error::{Error, Result};

/// Which payload the placeholder should render.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Feature off — `spawn_placeholder` is a no-op.
    None,
    /// Solid colour (`--color <hex>`).
    #[default]
    SolidColor,
    /// Last-frame image (`--image <path>`) found under the
    /// configured search paths; falls back to solid colour if no
    /// cached frame exists for the output.
    LastFrame,
}

/// Placeholder orchestration config. Lives alongside
/// [`crate::config::Config::fallback`] but kept as its own struct so
/// the placeholder feature can be toggled independently of the
/// dead-LWE fallback. Operators may want a solid colour for the
/// startup window even when they don't want a fallback for dead
/// LWEs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaceholderConfig {
    /// Master switch + payload selector. `None` disables the
    /// feature; `SolidColor` and `LastFrame` both spawn
    /// `paperforge-fallback`.
    #[serde(default)]
    pub mode: Mode,
    /// Hex colour (`#RRGGBB` or `#RGB`) used when `mode =
    /// SolidColor` or when `mode = LastFrame` cannot find a cached
    /// frame for the output. Default `#1a1a1a` (near-black).
    #[serde(default = "default_fallback_color")]
    pub fallback_color: String,
    /// How long to wait before sending `SIGUSR1` regardless of
    /// whether LWE has taken over. The daemon schedules a
    /// `tokio::time::sleep(ready_timeout_ms)` after spawning the
    /// placeholder; on wakeup it sends the release signal.
    /// Default 800ms (slightly above LWE's typical warmup).
    #[serde(default = "default_ready_timeout_ms")]
    pub ready_timeout_ms: u64,
}

impl Default for PlaceholderConfig {
    fn default() -> Self {
        Self {
            mode: Mode::SolidColor,
            fallback_color: default_fallback_color(),
            ready_timeout_ms: default_ready_timeout_ms(),
        }
    }
}

fn default_fallback_color() -> String {
    "#1a1a1a".to_string()
}

fn default_ready_timeout_ms() -> u64 {
    800
}

/// Search paths for the `LastFrame` mode. Reuses the same paths
/// the dead-LWE fallback scans (`Config::fallback.search_paths`).
/// The first existing file matching `last-frame-<OUTPUT>.png`
/// (case-sensitive) wins.
#[derive(Debug, Clone)]
pub struct SearchPaths {
    /// Ordered list of directories to scan. First match wins.
    pub paths: Vec<PathBuf>,
}

impl SearchPaths {
    /// Locate a cached last-frame image for `output`, or return
    /// `None` if no candidate exists. Walks the paths in order so
    /// the operator's explicit overrides (e.g. an
    /// `~/.local/share/backgrounds/last-frame-DP-1.png` snapshot)
    /// win over the cache default.
    pub fn locate(&self, output: &str) -> Option<PathBuf> {
        let needle = format!("last-frame-{output}.png");
        for root in &self.paths {
            let candidate = root.join(&needle);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }
}

/// A live placeholder process the daemon is waiting on. Drop the
/// handle (or call [`PlaceholderHandle::signal_release`]) to send
/// `SIGUSR1` so the binary exits cleanly. The timeout that the
/// caller schedules independently ensures the binary always
/// exits within `ready_timeout_ms`.
#[derive(Debug)]
pub struct PlaceholderHandle {
    /// PID of the spawned `paperforge-fallback` process.
    pub pid: i32,
    /// Resolved path to the binary, kept for diagnostics and
    /// potential restart-from-cache scenarios.
    pub binary: PathBuf,
    /// Name of the Wayland output this placeholder is bound to
    /// (e.g. `DP-1`, `eDP-1`).
    pub output: String,
    /// Configured ready timeout; mirrored here so callers can log
    /// the SLA against the actual elapsed time.
    pub timeout: Duration,
}

impl PlaceholderHandle {
    /// Send `SIGUSR1` to the placeholder binary. Idempotent — safe
    /// to call from a timeout task that may fire after the
    /// placeholder already exited (the `kill` syscall returns
    /// `ESRCH` for an unknown pid and we swallow that).
    pub fn signal_release(&self) -> Result<()> {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        let pid = Pid::from_raw(self.pid);
        match kill(pid, Signal::SIGUSR1) {
            Ok(()) => Ok(()),
            Err(nix::errno::Errno::ESRCH) => {
                // Process already gone — nothing to release.
                Ok(())
            }
            Err(e) => Err(Error::Other(anyhow::anyhow!(
                "signal_release({}): {e}",
                self.pid
            ))),
        }
    }
}

/// Trait for deciding what payload (`--color` / `--image`) the
/// placeholder binary should receive. Operators can swap the
/// default impl for a renderer that reads scene metadata or
/// reaches into a per-monitor cache. Today's default is the
/// pure-colour fallback.
pub trait PlaceholderRenderer: Send + Sync {
    /// Resolve the args for `output`. Returned tuple is
    /// `(Option<color>, Option<image>)` — at least one must be
    /// `Some` (the binary validates this).
    fn resolve(&self, output: &str) -> (Option<String>, Option<String>);

    /// Stable label for logs.
    fn name(&self) -> &'static str;
}

/// Default renderer: solid colour from `PlaceholderConfig`. Ignores
/// the output name. For the `LastFrame` mode, use
/// [`LastFramePlaceholder`].
#[derive(Debug, Clone)]
pub struct SolidColorPlaceholder {
    /// Hex colour string (e.g. `"#1a1a1a"`).
    pub color: String,
}

impl SolidColorPlaceholder {
    /// Construct a renderer with the given hex colour.
    pub fn new(color: impl Into<String>) -> Self {
        Self {
            color: color.into(),
        }
    }
}

impl PlaceholderRenderer for SolidColorPlaceholder {
    fn resolve(&self, _output: &str) -> (Option<String>, Option<String>) {
        (Some(self.color.clone()), None)
    }
    fn name(&self) -> &'static str {
        "solid-color"
    }
}

/// `LastFrame` mode renderer: scans `search_paths` for a cached
/// `last-frame-<output>.png`; falls back to solid colour when no
/// candidate exists (logs a warn so operators know their cache
/// is incomplete).
#[derive(Debug, Clone)]
pub struct LastFramePlaceholder {
    /// Directories to scan for `last-frame-<output>.png`.
    pub search_paths: SearchPaths,
    /// Hex colour used when no cached frame exists.
    pub fallback_color: String,
}

impl LastFramePlaceholder {
    /// Construct a renderer; `fallback_color` is used when no
    /// `last-frame-<output>.png` exists under any search path.
    pub fn new(search_paths: SearchPaths, fallback_color: impl Into<String>) -> Self {
        Self {
            search_paths,
            fallback_color: fallback_color.into(),
        }
    }
}

impl PlaceholderRenderer for LastFramePlaceholder {
    fn resolve(&self, output: &str) -> (Option<String>, Option<String>) {
        match self.search_paths.locate(output) {
            Some(p) => (None, Some(p.to_string_lossy().into_owned())),
            None => {
                tracing::warn!(
                    target: "paperforge",
                    "placeholder: no last-frame-<{output}>.png under search paths; \
                     falling back to solid colour {}",
                    self.fallback_color
                );
                (Some(self.fallback_color.clone()), None)
            }
        }
    }
    fn name(&self) -> &'static str {
        "last-frame"
    }
}

/// Build the renderer that matches `cfg.mode`. `SolidColor`
/// always wins for the colour; `LastFrame` requires search paths
/// and falls back internally. `Mode::None` returns `None` so the
/// caller can skip the spawn entirely.
pub fn renderer_for(
    cfg: &PlaceholderConfig,
    search_paths: Vec<PathBuf>,
) -> Option<Box<dyn PlaceholderRenderer>> {
    match cfg.mode {
        Mode::None => None,
        Mode::SolidColor => Some(Box::new(SolidColorPlaceholder::new(
            cfg.fallback_color.clone(),
        ))),
        Mode::LastFrame => Some(Box::new(LastFramePlaceholder::new(
            SearchPaths {
                paths: search_paths,
            },
            cfg.fallback_color.clone(),
        ))),
    }
}

/// Spawn the `paperforge-fallback` binary in placeholder mode.
/// `binary_path` is the resolved path to the companion binary
/// (typically `paperforge-fallback` on `PATH`); tests can pass an
/// explicit path. `renderer` decides the payload. Returns
/// `Ok(None)` when the feature is off or the renderer has nothing
/// to send (defensive).
///
/// The spawned process is detached from the daemon's process group
/// so a `setsid(2)` in the LWE spawn path doesn't kill it
/// accidentally. The pid is recorded in the returned handle so
/// the daemon can send `SIGUSR1` after the timeout.
pub async fn spawn_placeholder(
    binary_path: &Path,
    output: &str,
    renderer: &dyn PlaceholderRenderer,
    ready_timeout: Duration,
) -> Result<Option<PlaceholderHandle>> {
    let (color, image) = renderer.resolve(output);
    if color.is_none() && image.is_none() {
        return Ok(None);
    }
    let mut cmd = Command::new(binary_path);
    cmd.arg("--output").arg(output);
    if let Some(c) = &color {
        cmd.arg("--color").arg(c);
    }
    if let Some(i) = &image {
        cmd.arg("--image").arg(i);
    }
    cmd.arg("--ready-timeout-ms")
        .arg(ready_timeout.as_millis().to_string());
    // Detach stdio so the placeholder doesn't keep the daemon's
    // tokio runtime waiting on inherited FDs (mirrors the LWE
    // detach fix in `crates/paperforge-core/src/detach.rs`).
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: equivalent to the LWE spawn path — the placeholder
    // is a transient helper that should outlive any panic in the
    // daemon's process group. `as_std_mut()` exposes the underlying
    // `std::process::Command` so `pre_exec_setsid` (which targets
    // the std Command) can wire `setsid(2)` into the pre-fork
    // closure.
    crate::detach::pre_exec_setsid(cmd.as_std_mut());
    let child = cmd.spawn().map_err(|e| {
        Error::Other(anyhow::anyhow!(
            "spawn placeholder binary {}: {e}",
            binary_path.display()
        ))
    })?;
    let pid = child.id().ok_or_else(|| {
        Error::Other(anyhow::anyhow!(
            "spawned placeholder has no pid (reaped before id() returned)"
        ))
    })? as i32;
    tracing::info!(
        target: "paperforge",
        "placeholder spawned: output={} pid={} mode={}",
        output,
        pid,
        renderer.name(),
    );
    Ok(Some(PlaceholderHandle {
        pid,
        binary: binary_path.to_path_buf(),
        output: output.to_string(),
        timeout: ready_timeout,
    }))
}

/// Locate the `paperforge-fallback` binary. Checks (in order):
/// 1. `PAPERFORGE_FALLBACK_BIN` env var (operator override).
/// 2. `<next to the current executable>/paperforge-fallback`
///    (cargo-installed colocated binaries).
/// 3. `paperforge-fallback` on `PATH`.
///
/// Returns `Err` when nothing resolves — callers can downgrade to
/// "skip placeholder" if they prefer degraded UX.
pub fn locate_fallback_binary() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("PAPERFORGE_FALLBACK_BIN") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("paperforge-fallback");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    // PATH lookup. `which`-style via std::env::var("PATH") split.
    if let Ok(paths) = std::env::var("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("paperforge-fallback");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(Error::Other(anyhow::anyhow!(
        "paperforge-fallback binary not found (set PAPERFORGE_FALLBACK_BIN or add to PATH)"
    )))
}

#[cfg(test)]
#[allow(unsafe_code)] // env-var mutation in single-threaded test
mod tests {
    use super::*;

    /// Default config is solid colour + #1a1a1a + 800ms.
    #[test]
    fn placeholder_config_defaults_match_docstring() {
        let cfg = PlaceholderConfig::default();
        assert_eq!(cfg.mode, Mode::SolidColor);
        assert_eq!(cfg.fallback_color, "#1a1a1a");
        assert_eq!(cfg.ready_timeout_ms, 800);
    }

    /// `Mode::None` produces no renderer (spawn is skipped).
    #[test]
    fn renderer_for_mode_none_returns_none() {
        let cfg = PlaceholderConfig {
            mode: Mode::None,
            ..Default::default()
        };
        assert!(renderer_for(&cfg, vec![]).is_none());
    }

    /// `Mode::SolidColor` returns a SolidColorPlaceholder with the
    /// configured colour.
    #[test]
    fn renderer_for_solid_color_uses_config() {
        let cfg = PlaceholderConfig {
            mode: Mode::SolidColor,
            fallback_color: "#abcdef".into(),
            ..Default::default()
        };
        let r = renderer_for(&cfg, vec![]).unwrap();
        let (c, i) = r.resolve("DP-1");
        assert_eq!(c.as_deref(), Some("#abcdef"));
        assert!(i.is_none());
        assert_eq!(r.name(), "solid-color");
    }

    /// `LastFrame` mode picks the first existing file under the
    /// search paths in declared order.
    #[test]
    fn last_frame_search_walks_paths_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("last-frame-DP-1.png"), b"png").unwrap();
        std::fs::write(a.join("last-frame-DP-1.png"), b"png").unwrap();

        let sp = SearchPaths {
            paths: vec![a.clone(), b.clone()],
        };
        // a/ is first → wins (priority over b/).
        let got = sp.locate("DP-1").unwrap();
        assert!(got.starts_with(&a), "got {got:?}");
    }

    /// `LastFrame` falls back to the solid colour when no cached
    /// frame exists for the requested output.
    #[test]
    fn last_frame_falls_back_to_solid_color() {
        let cfg = PlaceholderConfig {
            mode: Mode::LastFrame,
            fallback_color: "#222222".into(),
            ..Default::default()
        };
        let r = renderer_for(&cfg, vec![]).unwrap();
        let (c, i) = r.resolve("DP-1");
        assert_eq!(c.as_deref(), Some("#222222"));
        assert!(i.is_none());
    }

    /// `LastFrame` picks the image when the cache exists.
    #[test]
    fn last_frame_picks_image_when_cache_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let frame = tmp.path().join("last-frame-DP-2.png");
        std::fs::write(&frame, b"png").unwrap();
        let cfg = PlaceholderConfig {
            mode: Mode::LastFrame,
            fallback_color: "#000000".into(),
            ..Default::default()
        };
        let r = renderer_for(&cfg, vec![tmp.path().to_path_buf()]).unwrap();
        let (c, i) = r.resolve("DP-2");
        assert!(c.is_none());
        assert_eq!(i.as_deref(), Some(frame.to_str().unwrap()));
    }

    /// `signal_release` returns `Ok(())` for an unknown pid
    /// (ESRCH). This is the no-op-degraded path: the timeout fires
    /// after the placeholder already exited cleanly.
    #[test]
    fn signal_release_swallows_esrch() {
        let h = PlaceholderHandle {
            pid: 2_999_999,
            binary: PathBuf::from("/bin/true"),
            output: "DP-1".into(),
            timeout: Duration::from_millis(800),
        };
        // 2_999_999 is overwhelmingly likely to not exist.
        // The contract under test is "doesn't error on dead pid";
        // a kernel-level ESRCH is the success path here.
        let r = h.signal_release();
        assert!(r.is_ok(), "ESRCH must be swallowed, got: {r:?}");
    }

    /// `locate_fallback_binary` honours `PAPERFORGE_FALLBACK_BIN`
    /// when the override points to an existing file.
    #[test]
    fn locate_fallback_binary_env_override() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = tmp.path().join("pf-fb");
        std::fs::write(&fake, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        // SAFETY: tests run single-threaded at the env-var layer;
        // concurrent test execution is the caller's responsibility.
        unsafe {
            std::env::set_var("PAPERFORGE_FALLBACK_BIN", &fake);
        };
        let got = locate_fallback_binary().unwrap();
        unsafe {
            std::env::remove_var("PAPERFORGE_FALLBACK_BIN");
        };
        assert_eq!(got, fake);
    }
}
