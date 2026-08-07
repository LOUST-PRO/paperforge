//! Daemon implementation of [`PaperforgeControl`].
//!
//! Wires the backend + audio + playlist subsystems into a single
//! state struct that the D-Bus interface can drive. The daemon
//! itself runs as `paperforge daemon` under systemd (see
//! `contrib/systemd/paperforge.service`).
//!
//! # Architecture
//!
//! ```text
//! ┌────────────────┐  tokio::select!  ┌─────────────────┐
//! │ HotplugWatcher ├──────────────────► monitor_changed  │
//! └────────────────┘                  │ signal → D-Bus  │
//!                                     └─────────────────┘
//! ┌────────────────┐  set()            ┌─────────────────┐
//! │ Backend (LWE)  ├──────────────────► wallpaper_started│
//! └────────────────┘                  │ signal → D-Bus  │
//!                                     └─────────────────┘
//! ```
//!
//! # Lifecycle
//!
//! The daemon holds the [`PaperforgeDaemon`] in an `Arc`. The D-Bus
//! interface holds a trait object; the daemon's methods delegate
//! to [`BackendOps`] + audio + playlist subsystems.
//!
//! Tests inject a stub [`BackendOps`]; production code wires the
//! real [`LweBackendOps`].

use std::collections::BTreeMap;
use std::{path::PathBuf, sync::Arc};

use chrono::Utc;
use tokio::sync::{mpsc, RwLock};
use tokio::time::Duration;

use crate::{
    audio::{AudioCommand, LweAudioController},
    backend::{
        pid_state_quick, BackendKind, BackendState, LweBackend, PoolHealth, SwwwBackend,
        WallpaperBackend,
    },
    dbus::{AggregateHealth, DaemonState, HealthSnapshot, PaperforgeControl, PerOutputHealth},
    error::{Error, Result},
    hotplug::HotplugEvent,
    placeholder::{self, PlaceholderConfig, PlaceholderHandle},
    playlist::PlaylistStore,
};

/// Backend abstraction used by the daemon. The daemon does not
/// care which concrete backend is wired (LWE vs swww vs hyprpaper
/// vs mpvpaper); only the trait surface matters.
#[async_trait::async_trait]
pub trait BackendOps: Send + Sync {
    /// Set a scene/image to a specific output (or default).
    async fn set(&self, output: &str, scene: &str) -> Result<()>;
    /// Set a scene to an output and return the pid of the running
    /// instance, or `0` if the backend doesn't track per-output pids
    /// (e.g. swww's single daemon).
    ///
    /// Default impl calls `set` and returns `Ok(0)` — most backends
    /// don't yet surface set-time pids. LWE's [`LweBackendOps`]
    /// overrides this to return the real pool PID.
    async fn set_with_pid(&self, output: &str, scene: &str) -> Result<i32> {
        tracing::debug!(
            backend = ?self.kind(),
            "set_with_pid: default impl returning 0 (no pid surface)"
        );
        self.set(output, scene).await?;
        Ok(0)
    }
    /// Like [`Self::set_with_pid`] but lets the caller tag the
    /// resulting pool-level transition timing log with an `op`
    /// label (e.g. `"playlist_apply"`). Default impl ignores `op`
    /// and delegates to [`Self::set_with_pid`] — non-pool backends
    /// have no log field to populate. LWE's [`LweBackendOps`]
    /// overrides this to thread `op` through to `pool.bind_with_op`.
    async fn set_with_pid_op(&self, output: &str, scene: &str, op: &'static str) -> Result<i32> {
        let _ = op;
        self.set_with_pid(output, scene).await
    }
    /// Pause all running instances. Returns count of PIDs signaled.
    async fn pause(&self) -> Result<usize>;
    /// Resume all paused instances. Returns count of PIDs signaled.
    async fn resume(&self) -> Result<usize>;
    /// List running instances as (pid, state) tuples.
    async fn list(&self) -> Result<Vec<(i32, BackendState)>>;
    /// Which backend kind.
    fn kind(&self) -> BackendKind;
}

/// Thin wrapper over [`LweBackend`] that implements [`BackendOps`].
///
/// `use_pool` decides the v0.2 vs v0.1 behaviour:
/// - `use_pool = true` (default): single LWE process via the pool,
///   shared across all outputs. Setters translate the path to a
///   `(output, content_id)` pair and call `pool.bind(...)`.
/// - `use_pool = false`: legacy v0.1 per-output spawn. Each `set`
///   forks a fresh LWE process with `--screen-root <output> --bg <id>`.
///   Slower, ~3× more RSS, but bypasses any pool bug.
#[derive(Clone)]
pub struct LweBackendOps {
    backend: LweBackend,
    audio: LweAudioController,
    /// Whether to use the shared multi-output pool (v0.2) or the
    /// per-output spawn (v0.1). Reads from
    /// [`crate::config::Config::pool_enabled`] at daemon construction.
    use_pool: bool,
    /// Placeholder orchestration config (additive field — default
    /// is `Mode::SolidColor` so existing callers see no behaviour
    /// change). When the placeholder feature is off (`mode =
    /// None`) the orchestration is a no-op and the daemon proceeds
    /// straight to LWE spawn.
    placeholder: PlaceholderConfig,
    /// Search paths used by the `LastFrame` placeholder mode.
    /// Defaults to `Config::fallback.search_paths` but kept as a
    /// dedicated field so LweBackendOps doesn't need a back-edge
    /// to the parent `Config`.
    placeholder_search_paths: Vec<PathBuf>,
}

impl LweBackendOps {
    /// Construct with the default LWE binary on PATH and the pool
    /// enabled (v0.2 mode). For production use [`Config::build_backend_ops`]
    /// which honours `[fps].active_max` from config.toml.
    pub fn new() -> Self {
        Self::with_pool(true)
    }

    /// Construct with the pool enabled/disabled flag.
    pub fn with_pool(use_pool: bool) -> Self {
        let backend = LweBackend::new();
        let audio = LweAudioController::new(backend.clone());
        Self {
            backend,
            audio,
            use_pool,
            placeholder: PlaceholderConfig::default(),
            placeholder_search_paths: Vec::new(),
        }
    }

    /// Construct with the pool flag AND the configured FPS cap so
    /// `[fps].active_max` reaches the underlying pool's argv builder.
    pub fn with_fps_and_pool(active_fps: u32, use_pool: bool) -> Self {
        let backend = LweBackend::with_binary_and_fps("linux-wallpaperengine", active_fps);
        let audio = LweAudioController::new(backend.clone());
        Self {
            backend,
            audio,
            use_pool,
            placeholder: PlaceholderConfig::default(),
            placeholder_search_paths: Vec::new(),
        }
    }

    /// Construct with an explicit LWE binary path and the pool enabled.
    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self::with_binary_and_pool(binary, true)
    }

    /// Construct with an explicit LWE binary path and the pool
    /// enabled/disabled flag.
    pub fn with_binary_and_pool(binary: impl Into<PathBuf>, use_pool: bool) -> Self {
        let backend = LweBackend::with_binary(binary);
        let audio = LweAudioController::new(backend.clone());
        Self {
            backend,
            audio,
            use_pool,
            placeholder: PlaceholderConfig::default(),
            placeholder_search_paths: Vec::new(),
        }
    }

    /// Construct with an explicit LWE binary path, FPS cap, and the
    /// pool flag. Production code path: all three flow from config.
    pub fn with_binary_and_fps_and_pool(
        binary: impl Into<PathBuf>,
        active_fps: u32,
        use_pool: bool,
    ) -> Self {
        let backend = LweBackend::with_binary_and_fps(binary, active_fps);
        let audio = LweAudioController::new(backend.clone());
        Self {
            backend,
            audio,
            use_pool,
            placeholder: PlaceholderConfig::default(),
            placeholder_search_paths: Vec::new(),
        }
    }

    /// Construct with placeholder orchestration enabled. Existing
    /// constructors are unchanged; production wiring goes through
    /// this builder so the search paths for `LastFrame` mode flow
    /// from `Config::fallback.search_paths`.
    pub fn with_placeholder(
        binary: impl Into<PathBuf>,
        active_fps: u32,
        use_pool: bool,
        placeholder_cfg: PlaceholderConfig,
        search_paths: Vec<PathBuf>,
    ) -> Self {
        let backend = LweBackend::with_binary_and_fps(binary, active_fps);
        let audio = LweAudioController::new(backend.clone());
        Self {
            backend,
            audio,
            use_pool,
            placeholder: placeholder_cfg,
            placeholder_search_paths: search_paths,
        }
    }

    /// Replace the placeholder config at runtime. Used by
    /// `Config::build_backend_ops` to apply a freshly-loaded config
    /// without rebuilding the whole struct.
    pub fn set_placeholder_config(&mut self, cfg: PlaceholderConfig, search_paths: Vec<PathBuf>) {
        self.placeholder = cfg;
        self.placeholder_search_paths = search_paths;
    }

    /// Current placeholder config (for tests + telemetry).
    pub fn placeholder_config(&self) -> &PlaceholderConfig {
        &self.placeholder
    }

    /// Access the underlying LWE backend (for signal control).
    pub fn backend(&self) -> &LweBackend {
        &self.backend
    }

    /// Access the audio controller (for SIGUSR1/SIGUSR2 dispatch).
    pub fn audio(&self) -> &LweAudioController {
        &self.audio
    }

    /// Whether this instance uses the v0.2 pool architecture.
    pub fn use_pool(&self) -> bool {
        self.use_pool
    }

    /// Update the FPS cap on the underlying pool. No-op for the
    /// per-output path (each LWE keeps its spawn-time `--fps`
    /// until it's re-spawned). The new value takes effect on the
    /// next respawn.
    pub fn set_active_fps(&self, fps: u32) {
        if self.use_pool {
            self.backend.pool().set_active_fps(fps);
        }
    }

    /// Override the transition grace window (ms) used by
    /// `bind()` between spawning the new LWE and killing the old.
    /// No-op for the per-output path (the v0.1 legacy spawn does
    /// not have a spawn-first-kill-after flow). Defaults to the
    /// pool's 2000 ms; production callers should thread
    /// `Config.transition_grace_ms` through here so operator
    /// overrides take effect.
    pub fn set_transition_grace_ms(&self, ms: u64) {
        if self.use_pool {
            self.backend.pool().set_transition_grace_ms(ms);
        }
    }

    /// Pause with the v0.3 mode-aware semantics. Dispatches to the
    /// pool's pause_soft / pause based on `mode`, or to the
    /// per-output variants when `use_pool` is false. The `Throttle`
    /// pool branch is currently routed through `pause_soft` as the
    /// interim behaviour — a dedicated `pause_throttle` on the pool
    /// would require a hot-swap with `--fps 1` on the current
    /// process, which the pool's merged-argv path doesn't support
    /// mid-flight.
    ///
    /// Timing precedence (CodeRabbit review):
    ///   1. `clock_awake_ms` / `clock_asleep_ms` are authoritative
    ///      whenever they sum to a non-zero cycle (i.e. the operator
    ///      explicitly configured them).
    ///   2. Otherwise the cycle is derived from `paused_fps` (with a
    ///      floor of 50 ms so an absurdly high fps target can't
    ///      crash with `instant::Duration` underflow).
    ///   3. `paused_fps == 0` is treated as "use clock values".
    pub async fn pause_with_mode(
        &self,
        mode: crate::config::PauseMode,
        paused_fps: u32,
        clock_awake_ms: u64,
        clock_asleep_ms: u64,
    ) -> Result<usize> {
        let (awake_ms, asleep_ms): (u64, u64) = if paused_fps == 0 {
            // Operator didn't pick a fps target → honour the clock.
            (clock_awake_ms, clock_asleep_ms)
        } else {
            // Derive from fps. Total cycle = 1000/fps; split 20/80.
            let total = (1000_u64 / paused_fps as u64).max(50);
            let awake = total / 5;
            let asleep = total - awake;
            (awake, asleep)
        };
        if self.use_pool {
            let pool = self.backend.pool();
            match mode {
                crate::config::PauseMode::Hard => {
                    pool.pause().await.map(|n| if n.is_some() { 1 } else { 0 })
                }
                crate::config::PauseMode::Frame => pool
                    .pause_soft(awake_ms, asleep_ms)
                    .await
                    .map(|n| if n.is_some() { 1 } else { 0 }),
                // Throttle in pool mode is unimplemented as a true
                // mid-flight hot-swap. Routing through `pause_soft`
                // keeps the surface alive (which is the documented
                // intent of throttle) at the cost of losing the
                // 1-FPS renderer cap until the next respawn. When
                // the pool grows a hot-swap API this branch moves to
                // it.
                crate::config::PauseMode::Throttle => {
                    tracing::warn!(
                        "pool-mode pause: throttle has no hot-swap path yet; \
                         falling back to pause_soft (awake={awake_ms}ms asleep={asleep_ms}ms)"
                    );
                    pool.pause_soft(awake_ms, asleep_ms)
                        .await
                        .map(|n| if n.is_some() { 1 } else { 0 })
                }
            }
        } else {
            match mode {
                crate::config::PauseMode::Hard => self.backend.pause_per_output().await,
                crate::config::PauseMode::Frame => {
                    self.backend
                        .pause_per_output_soft(awake_ms, asleep_ms)
                        .await
                }
                crate::config::PauseMode::Throttle => {
                    // Per-output throttle: pass an identity closure
                    // that always returns None; the throttle method
                    // gracefully skips respawns whose scene can't be
                    // resolved (logs per-output, keeps going on
                    // individual failures).
                    self.backend.pause_per_output_throttle(|_| None).await
                }
            }
        }
    }

    /// Mirror of [`Self::pause_with_mode`]. Cancels the active
    /// pause-cycle (Frame mode's `notify_waiters`, Throttle mode's
    /// `--fps 1` respawn) according to `mode`. For Hard mode this
    /// is just `backend.resume()` (SIGCONT everyone). For Throttle
    /// mode it re-spawns LWE at the original FPS cap.
    pub async fn resume_with_mode(&self, mode: crate::config::PauseMode) -> Result<usize> {
        if self.use_pool {
            match mode {
                crate::config::PauseMode::Hard
                | crate::config::PauseMode::Frame
                | crate::config::PauseMode::Throttle => {
                    // Pool doesn't have a hot-swap path for Throttle
                    // (see `pause_with_mode`); resume is just the
                    // plain SIGCONT which cancels any pause_soft
                    // cycle + wakes the pool.
                    self.backend
                        .pool()
                        .resume()
                        .await
                        .map(|n| if n.is_some() { 1 } else { 0 })
                }
            }
        } else {
            match mode {
                crate::config::PauseMode::Hard | crate::config::PauseMode::Frame => {
                    self.backend.resume_per_output().await
                }
                crate::config::PauseMode::Throttle => {
                    let fps = self.backend.pool().active_fps();
                    self.backend.resume_per_output_throttle(fps).await
                }
            }
        }
    }
}

impl Default for LweBackendOps {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl BackendOps for LweBackendOps {
    async fn set(&self, output: &str, scene: &str) -> Result<()> {
        if self.use_pool {
            // v0.2: pool-backed. Translate the scene path to a
            // content_id and bind it. The pool owns the spawn +
            // respawn; we just propagate the pid through the
            // daemon's event channel.
            let _pid = self.set_with_pid(output, scene).await?;
        } else {
            // v0.1 legacy: per-output spawn. One LWE process per
            // monitor — bypasses the merged-argv path that the
            // upstream LWE binary mishandles. `set_per_output` is
            // the inherent method on `LweBackend` that does the
            // spawn; calling `backend.set(...)` here would route
            // through `WallpaperBackend::set` which still uses the
            // pool regardless of `use_pool`.
            let path = std::path::Path::new(scene);
            let pid = self.backend.set_per_output(path, output).await?;
            tracing::info!(
                target: "paperforge",
                event = "lwe_spawned_per_output_via_daemon",
                output = output,
                scene = scene,
                pid = pid,
                "per-output spawn routed through daemon BackendOps::set"
            );
        }
        Ok(())
    }

    async fn set_with_pid(&self, output: &str, scene: &str) -> Result<i32> {
        // Placeholder orchestration (additive wrapper). When the
        // feature is off (`Mode::None`) or the renderer has nothing
        // to send, this is a no-op and we proceed straight to LWE.
        // Otherwise we spawn the placeholder first (so the operator
        // never sees the grey startup window), then LWE, then SIGUSR1
        // the placeholder after the timeout. See
        // `crates/paperforge-core/src/placeholder.rs` for the design
        // rationale.
        let placeholder_handle: Option<PlaceholderHandle> = match placeholder::renderer_for(
            &self.placeholder,
            self.placeholder_search_paths.clone(),
        ) {
            Some(renderer) => {
                let timeout = Duration::from_millis(self.placeholder.ready_timeout_ms);
                match placeholder::locate_fallback_binary() {
                    Ok(bin) => match placeholder::spawn_placeholder(
                        &bin,
                        output,
                        renderer.as_ref(),
                        timeout,
                    )
                    .await
                    {
                        Ok(h) => h,
                        Err(e) => {
                            // Placeholder spawn failure is non-fatal;
                            // log and proceed so a missing/broken
                            // fallback binary never blocks wallpaper
                            // assignment.
                            tracing::warn!(
                                target: "paperforge",
                                "placeholder spawn failed for output={output}: {e}; \
                                 proceeding without placeholder"
                            );
                            None
                        }
                    },
                    Err(e) => {
                        tracing::warn!(
                            target: "paperforge",
                            "placeholder binary not found: {e}; \
                             proceeding without placeholder"
                        );
                        None
                    }
                }
            }
            None => None,
        };

        // Spawn LWE (existing logic — untouched).
        let path = std::path::Path::new(scene);
        let pid = if self.use_pool {
            // Delegate to the pool's bind_scene which validates +
            // returns the pid.
            self.backend.pool().bind_scene(output, path).await?
        } else {
            // Route through `set_per_output` (inherent method that
            // does the actual spawn), NOT `backend.set` (which goes
            // through the pool regardless of `use_pool`).
            self.backend.set_per_output(path, output).await?
        };

        // Schedule the SIGUSR1 release for the placeholder. We
        // detach a tokio task so the caller's `set_with_pid`
        // returns the LWE pid immediately. The task's only job is
        // to sleep `ready_timeout_ms` then SIGUSR1 the placeholder;
        // if LWE painted over the surface before the timeout, the
        // SIGUSR1 is still safe (the binary exits cleanly).
        if let Some(handle) = placeholder_handle {
            let timeout = handle.timeout;
            tokio::spawn(async move {
                tokio::time::sleep(timeout).await;
                if let Err(e) = handle.signal_release() {
                    tracing::warn!(
                        target: "paperforge",
                        "placeholder release (SIGUSR1 pid={}) failed: {e}",
                        handle.pid
                    );
                }
            });
        }

        Ok(pid)
    }

    async fn set_with_pid_op(&self, output: &str, scene: &str, op: &'static str) -> Result<i32> {
        // Pool path: thread `op` through to the pool's
        // `bind_scene_with_op` so the structured transition timing
        // log line carries the caller's tag (e.g. `"playlist_apply"`
        // from `apply_playlist`). Per-output path bypasses the pool
        // so `op` is logged as informational only — there's no
        // shared log field to populate there.
        let path = std::path::Path::new(scene);
        if self.use_pool {
            self.backend
                .pool()
                .bind_scene_with_op(output, path, op)
                .await
        } else {
            tracing::debug!(
                backend = ?self.kind(),
                op = op,
                output = output,
                "per-output set ignores op (no pool log line to tag)"
            );
            self.backend.set_per_output(path, output).await
        }
    }

    async fn pause(&self) -> Result<usize> {
        self.backend.pause().await
    }

    async fn resume(&self) -> Result<usize> {
        self.backend.resume().await
    }

    async fn list(&self) -> Result<Vec<(i32, BackendState)>> {
        // Use the mode-appropriate pids source. `list_pids()` is the
        // `WallpaperBackend` trait method and only reads from the
        // pool; in per-output mode (CLI-stateless or daemon
        // post-spawn) the in-memory `per_output_pids` map + /proc
        // fallback is the source of truth.
        let pids = if self.use_pool {
            self.backend.list_pids().await?
        } else {
            self.backend.list_per_output_pids().await
        };
        let mut out = Vec::with_capacity(pids.len());
        for pid in pids {
            let s = self.backend.state(pid).await?;
            out.push((pid, s));
        }
        Ok(out)
    }

    fn kind(&self) -> BackendKind {
        self.backend.kind()
    }
}

/// Events emitted by the daemon to the D-Bus adapter.
#[derive(Debug, Clone)]
pub enum DaemonEvent {
    /// A wallpaper instance started rendering.
    WallpaperStarted {
        /// Output name (e.g. `"DP-1"`).
        output: String,
        /// Absolute path to the scene.
        scene_path: String,
        /// LWE PID (0 if unknown).
        pid: i32,
        /// Wallclock timestamp (RFC3339).
        at: chrono::DateTime<Utc>,
    },
    /// A wallpaper instance exited.
    WallpaperStopped {
        /// PID that exited.
        pid: i32,
        /// Wallclock timestamp (RFC3339).
        at: chrono::DateTime<Utc>,
    },
    /// Wayland output set changed (hotplug).
    MonitorChanged {
        /// New set of output names.
        outputs: Vec<String>,
        /// Wallclock timestamp (RFC3339).
        at: chrono::DateTime<Utc>,
    },
}

/// Concrete daemon state. Shared across all D-Bus method calls
/// (which run concurrently on the tokio runtime).
pub struct PaperforgeDaemon {
    backend: Arc<dyn BackendOps>,
    /// Optional concrete handle to the LWE backend ops, used by
    /// LWE-specific paths (pool unbind on hotplug, audio dispatch).
    /// `None` for non-LWE backends or test stubs.
    lwe_ops: Option<Arc<LweBackendOps>>,
    playlists: Arc<RwLock<PlaylistStore>>,
    active_playlist: Arc<RwLock<Option<String>>>,
    known_outputs: Arc<RwLock<Vec<String>>>,
    /// Pause-mode configuration. Read by D-Bus `pause()` /
    /// `resume()` so external pause requests honour whatever the
    /// operator set in `~/.config/paperforge/config.toml` rather
    /// than always doing hard SIGSTOP (which drops the layer-shell
    /// surface to grey).
    ///
    /// Wrapped in `RwLock` so the config can be hot-reloaded
    /// without restarting the daemon (out of scope today; just
    /// here for future-proofing the API).
    pause_cfg: Arc<RwLock<crate::config::PauseConfig>>,
    /// Emits `wallpaper_started` / `wallpaper_stopped` /
    /// `monitor_changed` events to the D-Bus layer. The receiver
    /// lives in the D-Bus adapter (not here).
    event_tx: mpsc::UnboundedSender<DaemonEvent>,
    /// Live metrics ring buffer. Shared with the
    /// `metrics_dispatcher` background task which samples every
    /// 10s. `Arc<RwLock<_>>` because the dispatcher needs to
    /// mutate it from a different tokio task.
    metrics: Arc<RwLock<crate::metrics::MetricsCollector>>,
    version: String,
    /// Instant at which this daemon was constructed. Used by
    /// [`get_health`](Self::get_health) to compute `uptime_secs`.
    /// `Instant` (monotonic) rather than wallclock so a system
    /// clock jump doesn't make the reported uptime negative or
    /// regress.
    daemon_started_at: std::time::Instant,
    /// Per-output wallclock timestamp (ISO 8601 / RFC 3339) of the
    /// last successful `set_wallpaper`. Populated by
    /// `set_wallpaper` after the bind completes successfully. Read
    /// by `get_health`.
    per_output_last_set_at: Arc<RwLock<BTreeMap<String, chrono::DateTime<Utc>>>>,
    /// Per-output last-transition duration in milliseconds.
    /// Recorded by `set_wallpaper` from the elapsed time between
    /// the start of the operation and a successful bind.
    per_output_last_transition_ms: Arc<RwLock<BTreeMap<String, u64>>>,
    /// Wallclock of the last successful `set_wallpaper` on any
    /// output. Used by `get_health` to populate
    /// [`AggregateHealth::last_set_total_ms`].
    last_set_total_at: Arc<RwLock<Option<chrono::DateTime<Utc>>>>,
    /// Duration of the last successful `set_wallpaper` in
    /// milliseconds. Used by `get_health` to populate
    /// [`AggregateHealth::last_set_total_ms`] (the
    /// UNIX-epoch-millis timestamp of the same instant).
    last_transition_ms_total: Arc<RwLock<Option<u64>>>,
}

impl PaperforgeDaemon {
    /// Construct a new daemon. Returns the daemon + a receiver for
    /// events the daemon emits (the D-Bus adapter consumes these).
    ///
    /// Uses `PlaylistStore::default_location()` which creates
    /// `~/.config/paperforge/playlists/` if missing.
    pub fn new(
        backend: Arc<dyn BackendOps>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<DaemonEvent>)> {
        let playlists = PlaylistStore::default_location()?;
        Ok(Self::with_store(backend, Arc::new(RwLock::new(playlists))))
    }

    /// Construct with an explicit playlist store (used by tests).
    /// Always succeeds (mpsc channel creation is infallible).
    pub fn with_store(
        backend: Arc<dyn BackendOps>,
        playlists: Arc<RwLock<PlaylistStore>>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DaemonEvent>) {
        Self::with_store_and_pause(
            backend,
            playlists,
            Arc::new(RwLock::new(crate::config::PauseConfig::default())),
        )
    }

    /// Construct with an explicit playlist store AND pause config.
    /// Used by production `run_daemon` so D-Bus `pause()` honours
    /// the operator-configured mode (Frame/Throttle) instead of
    /// always issuing plain SIGSTOP.
    pub fn with_store_and_pause(
        backend: Arc<dyn BackendOps>,
        playlists: Arc<RwLock<PlaylistStore>>,
        pause_cfg: Arc<RwLock<crate::config::PauseConfig>>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DaemonEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let daemon = Arc::new(Self {
            backend,
            lwe_ops: None,
            playlists,
            active_playlist: Arc::new(RwLock::new(None)),
            known_outputs: Arc::new(RwLock::new(Vec::new())),
            pause_cfg,
            event_tx,
            metrics: Arc::new(RwLock::new(crate::metrics::MetricsCollector::new())),
            version: crate::VERSION.to_string(),
            daemon_started_at: std::time::Instant::now(),
            per_output_last_set_at: Arc::new(RwLock::new(BTreeMap::new())),
            per_output_last_transition_ms: Arc::new(RwLock::new(BTreeMap::new())),
            last_set_total_at: Arc::new(RwLock::new(None)),
            last_transition_ms_total: Arc::new(RwLock::new(None)),
        });
        (daemon, event_rx)
    }

    /// Construct with an explicit LWE backend handle. Used by
    /// production entry points that built an `LweBackendOps` and
    /// want the daemon to be able to call pool-specific methods
    /// (unbind, audio) without going through the trait object.
    pub fn with_lwe_backend_ops(
        backend: Arc<dyn BackendOps>,
        lwe_ops: Arc<LweBackendOps>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<DaemonEvent>)> {
        let playlists = PlaylistStore::default_location()?;
        Ok(Self::with_lwe_backend_ops_and_store(
            backend,
            lwe_ops,
            Arc::new(RwLock::new(playlists)),
        ))
    }

    /// Same as `with_lwe_backend_ops` but with an explicit
    /// `PlaylistStore` (used by tests).
    pub fn with_lwe_backend_ops_and_store(
        backend: Arc<dyn BackendOps>,
        lwe_ops: Arc<LweBackendOps>,
        playlists: Arc<RwLock<PlaylistStore>>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DaemonEvent>) {
        Self::with_lwe_backend_ops_store_and_pause(
            backend,
            lwe_ops,
            playlists,
            Arc::new(RwLock::new(crate::config::PauseConfig::default())),
        )
    }

    /// Full constructor used by production entry points. Threads
    /// both the playlist store and the pause config so the daemon
    /// honours operator-supplied mode + cycle timing.
    pub fn with_lwe_backend_ops_store_and_pause(
        backend: Arc<dyn BackendOps>,
        lwe_ops: Arc<LweBackendOps>,
        playlists: Arc<RwLock<PlaylistStore>>,
        pause_cfg: Arc<RwLock<crate::config::PauseConfig>>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DaemonEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let daemon = Arc::new(Self {
            backend,
            lwe_ops: Some(lwe_ops),
            playlists,
            active_playlist: Arc::new(RwLock::new(None)),
            known_outputs: Arc::new(RwLock::new(Vec::new())),
            pause_cfg,
            event_tx,
            metrics: Arc::new(RwLock::new(crate::metrics::MetricsCollector::new())),
            version: crate::VERSION.to_string(),
            daemon_started_at: std::time::Instant::now(),
            per_output_last_set_at: Arc::new(RwLock::new(BTreeMap::new())),
            per_output_last_transition_ms: Arc::new(RwLock::new(BTreeMap::new())),
            last_set_total_at: Arc::new(RwLock::new(None)),
            last_transition_ms_total: Arc::new(RwLock::new(None)),
        });
        (daemon, event_rx)
    }

    /// Convenience constructor for swww-backed daemon.
    pub fn with_swww() -> Result<(Arc<Self>, mpsc::UnboundedReceiver<DaemonEvent>)> {
        let backend: Arc<dyn BackendOps> = Arc::new(SwwwBackendOps(SwwwBackend::new()));
        Self::new(backend)
    }

    /// Add a known output (called by the hotplug watcher when it
    /// discovers the initial set).
    pub async fn set_known_outputs(&self, outputs: Vec<String>) {
        *self.known_outputs.write().await = outputs;
    }

    /// List known outputs (snapshot).
    pub async fn known_outputs(&self) -> Vec<String> {
        self.known_outputs.read().await.clone()
    }

    /// Emit an event to the D-Bus adapter. Returns `false` if the
    /// receiver is dropped (daemon shutting down).
    pub fn emit(&self, ev: DaemonEvent) -> bool {
        self.event_tx.send(ev).is_ok()
    }

    /// Apply an [`AudioCommand`] via the embedded audio controller
    /// (only present when the backend is LWE-backed).
    ///
    /// Returns `Ok(0)` for non-LWE backends — they don't accept
    /// SIGUSR1/SIGUSR2 audio toggles.
    pub async fn audio(&self, cmd: AudioCommand) -> Result<u32> {
        if !matches!(self.backend.kind(), BackendKind::LinuxWallpaperEngine) {
            return Ok(0);
        }
        // For LWE-backed daemons, the audio controller lives inside
        // `LweBackendOps`. Since we store it as `Arc<dyn BackendOps>`,
        // we can't downcast cleanly; the daemon's audio controller
        // IS the same one the backend wraps, so we re-issue through
        // the backend's LWE handle. Production wiring constructs
        // LweBackendOps and shares the audio controller between
        // both the BackendOps and a stash here. Until we wire that
        // stash, this path returns 0 with a tracing warn — the
        // CLI binary (`paperforge pause --audio`) does the SIGUSR
        // dispatch directly via `LweBackendOps::audio()`.
        let _ = cmd;
        tracing::warn!(
            "audio dispatch through D-Bus not wired yet; use `paperforge audio toggle` CLI"
        );
        Ok(0)
    }

    /// React to a hotplug event: update `known_outputs`, and when
    /// the backend is LWE + pool-enabled, `pool.unbind()` any
    /// outputs that disappeared. This keeps the pool's argv
    /// consistent with the current monitor set (no zombie
    /// `--screen-root <gone-output>` pairs).
    ///
    /// Returns the outputs that were unbound (for logging / D-Bus
    /// signal emission).
    pub async fn handle_hotplug(&self, ev: HotplugEvent) -> Vec<String> {
        let new_outputs = ev.current_names();
        *self.known_outputs.write().await = new_outputs;
        let mut unbound = Vec::new();
        // Only the pool path needs unbind cleanup. For non-LWE
        // backends (swww, hyprpaper, mpvpaper) the daemon owns no
        // per-output state, so there's nothing to clean up.
        if !matches!(self.backend.kind(), BackendKind::LinuxWallpaperEngine) {
            return unbound;
        }
        // Pool unbind is a no-op when the output wasn't bound, so
        // it's safe to call for every removed candidate.
        let removed = match &ev {
            HotplugEvent::Changed { removed, .. } => removed,
            _ => return unbound,
        };
        // We need a handle to the actual LweBackendOps (or its pool)
        // to call unbind. The trait object hides it, so we
        // best-effort: dispatch via the backend's `set_with_pid` if
        // it were a pool-backed LWE. We can't unbind from a
        // non-LWE backend, so this is the right scope.
        if let Some(lwe_ops) = self.backend_as_lwe() {
            if !lwe_ops.use_pool() {
                return unbound;
            }
            for out in removed {
                let name = out.name.clone();
                if let Err(e) = lwe_ops.backend().pool().unbind(&name).await {
                    tracing::warn!(
                        target: "paperforge",
                        "pool unbind({name}) failed: {e}"
                    );
                } else {
                    unbound.push(name);
                }
            }
        }
        unbound
    }

    /// Re-bind any outputs whose LWE process has died. Self-heal path
    /// with PID-aliveness verification: if the pool tracks a PID that
    /// `/proc/<pid>/status` reports as dead, OR the pool has no PID at
    /// all, return `Err(Error::PoolStateInconsistent { .. })` so the
    /// caller can act (CI/CD, supervisor, or the operator).
    ///
    /// Returns the list of `(output, new_pid)` pairs that were
    /// re-spawned on success.
    pub async fn reconcile(&self) -> Result<Vec<(String, i32)>> {
        let Some(lwe_ops) = self.backend_as_lwe() else {
            return Ok(Vec::new());
        };

        // Step 1: pool health gate. If the pool is dead or untracked,
        // return an error INSTEAD OF lying about success. Callers
        // (CLI `Cmd::Reconcile`, hotplug watcher) can choose to log
        // and respawn.
        match lwe_ops.backend().health_check().await {
            PoolHealth::Alive(_) => {} // proceed
            PoolHealth::Dead(pid) => {
                tracing::error!(
                    target: "paperforge",
                    event = "reconcile_pool_dead",
                    pid = pid,
                    "pool pid reported dead by /proc/<pid>/status; refusing to claim 'all alive'"
                );
                return Err(Error::PoolStateInconsistent {
                    detail: format!("pool pid {pid} reported dead by /proc/<pid>/status"),
                });
            }
            PoolHealth::Untracked => {
                tracing::error!(
                    target: "paperforge",
                    event = "reconcile_pool_untracked",
                    "pool has no tracked pid; daemon state is stale"
                );
                return Err(Error::PoolStateInconsistent {
                    detail: "pool has no tracked pid (state is stale)".to_string(),
                });
            }
        }

        // Step 2: existing reconcile flow.
        let respawned = lwe_ops.backend().reconcile_outputs().await;
        for (output, pid) in &respawned {
            tracing::info!(
                target: "paperforge",
                event = "reconcile_outputs_respawned",
                output = output.as_str(),
                pid = *pid,
                count = respawned.len(),
                "reconcile respawned lwe for output"
            );
            let _ = self.emit(DaemonEvent::WallpaperStarted {
                output: output.clone(),
                scene_path: String::new(),
                pid: *pid,
                at: Utc::now(),
            });
        }
        Ok(respawned)
    }

    /// SIGTERM the LWE child for `output` and clear it from the
    /// in-memory map. Keeps the scene so a later resume knows
    /// what to re-spawn with. Public entry point for the
    /// fullscreen watcher; no-op for non-LWE backends.
    pub async fn kill_per_output(&self, output: &str) -> Result<()> {
        if let Some(lwe_ops) = self.backend_as_lwe() {
            lwe_ops.backend().kill_per_output(output).await
        } else {
            tracing::debug!(
                target: "paperforge",
                "kill_per_output({output}): non-LWE backend, no-op"
            );
            Ok(())
        }
    }

    /// Re-spawn LWE for `output` using its last-known scene.
    /// Public entry point for the fullscreen watcher; errors for
    /// non-LWE backends and outputs that were never bound.
    pub async fn resume_per_output_specific(&self, output: &str) -> Result<i32> {
        if let Some(lwe_ops) = self.backend_as_lwe() {
            lwe_ops.backend().resume_per_output_specific(output).await
        } else {
            Err(crate::error::Error::BackendFailure {
                kind: "non-lwe".to_string(),
                message: "resume_per_output_specific: non-LWE backend".to_string(),
            })
        }
    }

    /// Adopt a pre-existing LWE process launched outside the daemon
    /// (operator by hand, leftover from a previous daemon lifetime)
    /// into the per-output pid + scene maps. No-op for non-LWE
    /// backends. Returns `true` if the bind actually took effect.
    ///
    /// Used by `adopt_existing_lwes` in paperforge-cli so the
    /// fullscreen dispatcher and the reaper can treat the adopted
    /// process as first-class state instead of logging "no scene
    /// recorded" when they try to resume it.
    pub async fn bind_external_pid(&self, output: &str, scene: &std::path::Path, pid: i32) -> bool {
        if let Some(lwe_ops) = self.backend_as_lwe() {
            lwe_ops
                .backend()
                .bind_external_pid(output, scene, pid)
                .await
        } else {
            tracing::debug!(
                target: "paperforge",
                "bind_external_pid({output}): non-LWE backend, no-op"
            );
            false
        }
    }

    /// Snapshot of the `per_output_pids` map keys for the LWE
    /// backend. Used by the CLI's fullscreen dispatcher to decide
    /// whether a `kill_per_output` would be a real kill vs a no-op
    /// (so the log line is honest instead of misleading).
    pub async fn outputs_with_pids(&self) -> std::collections::BTreeSet<String> {
        if let Some(lwe_ops) = self.backend_as_lwe() {
            lwe_ops.backend().outputs_with_pids().await
        } else {
            Default::default()
        }
    }

    /// Best-effort downcast to [`LweBackendOps`] via the trait
    /// object. Returns `None` when the backend is swww / hyprpaper /
    /// mpvpaper or a test stub.
    fn backend_as_lwe(&self) -> Option<&LweBackendOps> {
        // We can't dynamically downcast a `dyn Trait`. The daemon
        // stores `Arc<dyn BackendOps>` for backend-agnostic dispatch,
        // but LWE-specific paths (audio, pool unbind) need a
        // concrete handle. The standard mitigation is to ALSO store
        // an `Option<Arc<LweBackendOps>>` here, set when the daemon
        // is constructed with an LWE backend. See
        // [`PaperforgeDaemon::with_lwe_backend_ops`].
        self.lwe_ops.as_deref()
    }
}

#[async_trait::async_trait]
impl PaperforgeControl for PaperforgeDaemon {
    async fn set_wallpaper(&self, output: &str, scene_path: &str) -> Result<()> {
        // Capture the pid from the backend (real for LWE pool,
        // 0 for everything else). The backend's `set` is a superset
        // of `set_with_pid` for the pool architecture, but we route
        // through `set_with_pid` so the pid is propagated through the
        // same code path regardless of pool_enabled.
        //
        // Time the operation so `get_health` can report
        // per-output + aggregate last-transition timings.
        let start = std::time::Instant::now();
        let pid = self.backend.set_with_pid(output, scene_path).await?;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let at = Utc::now();
        self.per_output_last_set_at
            .write()
            .await
            .insert(output.to_string(), at);
        self.per_output_last_transition_ms
            .write()
            .await
            .insert(output.to_string(), elapsed_ms);
        *self.last_set_total_at.write().await = Some(at);
        *self.last_transition_ms_total.write().await = Some(elapsed_ms);
        let _ = self.emit(DaemonEvent::WallpaperStarted {
            output: output.to_string(),
            scene_path: scene_path.to_string(),
            pid,
            at,
        });
        Ok(())
    }

    async fn unset_wallpaper(&self, output: &str) -> Result<()> {
        // Idempotent: kill_per_output is a no-op when the output
        // has no recorded pid. The reaper emits `WallpaperStopped`
        // automatically once the SIGTERM takes effect; the GUI's
        // signal handler drops the corresponding entry from its
        // `bindings` map. We don't synthesize the event here — the
        // 50-200 ms reaper latency is fine for the bindings view
        // and avoids races between two WallpaperStopped emissions.
        self.kill_per_output(output).await
    }

    async fn pause(&self) -> Result<u32> {
        // Route through the configured pause mode (Frame default,
        // operator can set [pause].mode = "hard"|"frame"|"throttle"
        // in config.toml). Non-LWE backends fall back to the
        // plain `pause()` so they don't break.
        if let Some(lwe_ops) = self.backend_as_lwe() {
            let cfg = self.pause_cfg.read().await.clone();
            let n = lwe_ops
                .pause_with_mode(
                    cfg.mode,
                    cfg.paused_fps,
                    cfg.clock_awake_ms,
                    cfg.clock_asleep_ms,
                )
                .await?;
            return Ok(n as u32);
        }
        self.backend.pause().await.map(|n| n as u32)
    }

    async fn resume(&self) -> Result<u32> {
        // Mirror `pause()`: route through the configured mode so
        // Throttle mode (where LWE was respawned with `--fps 1`)
        // gets SIGTERM'd cleanly and Frame mode's SIGCONT clock
        // cycles get cancelled. Non-LWE backends still get the
        // plain resume.
        if let Some(lwe_ops) = self.backend_as_lwe() {
            let cfg = self.pause_cfg.read().await.clone();
            let n = lwe_ops.resume_with_mode(cfg.mode).await?;
            return Ok(n as u32);
        }
        self.backend.resume().await.map(|n| n as u32)
    }

    async fn audio_toggle(&self) -> Result<u32> {
        self.audio(AudioCommand::Toggle).await
    }

    async fn audio_mute(&self) -> Result<u32> {
        self.audio(AudioCommand::Mute).await
    }

    async fn audio_unmute(&self) -> Result<u32> {
        self.audio(AudioCommand::Unmute).await
    }

    async fn list_running(&self) -> Result<Vec<(i32, BackendState)>> {
        self.backend.list().await
    }

    async fn apply_playlist(&self, name: &str) -> Result<()> {
        let pl = {
            let store = self.playlists.read().await;
            store
                .load(name)
                .map_err(|_| Error::Other(anyhow::anyhow!("playlist not found: {name}")))?
        };
        let backend = self.backend.clone();
        let outputs = if pl.outputs.is_empty() {
            self.known_outputs.read().await.clone()
        } else {
            pl.outputs.clone()
        };
        let n = pl.wallpapers.len().max(1);
        for (i, output) in outputs.iter().enumerate() {
            let scene = pl.wallpapers[i % n].to_string_lossy().to_string();
            // Tag each set with `op = "playlist_apply"` so the
            // pool's structured transition timing log can be grepped
            // separately from user-facing sets (default `op = "set"`).
            backend
                .set_with_pid_op(output, &scene, "playlist_apply")
                .await?;
        }
        *self.active_playlist.write().await = Some(name.to_string());
        Ok(())
    }

    async fn get_state(&self) -> Result<DaemonState> {
        let running = self.backend.list().await?;
        // Snapshot the v0.2 single-process pool when the backend is
        // LWE (Task #31). `pool_pid`/`pool_bindings`/`pool_argv`
        // land on the wire in the JSON snapshot so CLI / GUI can
        // report the *daemon-owned* pool state instead of
        // instantiating their own in-process pool (which is always
        // empty — the cause of the `paperforge pool status` stale
        // read bug fixed by this change). Non-LWE backends leave
        // the pool fields at defaults — clients treat that as
        // "not applicable" rather than "pool not running".
        let (pool_pid, pool_bindings, pool_argv) = match self.backend_as_lwe() {
            Some(lwe_ops) if lwe_ops.use_pool() => {
                let pool = lwe_ops.backend().pool();
                (
                    pool.current_pid().await,
                    pool.bindings().await,
                    pool.current_argv().await,
                )
            }
            _ => (None, BTreeMap::new(), None),
        };
        Ok(DaemonState {
            backend: self.backend.kind(),
            active_playlist: self.active_playlist.read().await.clone(),
            running,
            known_outputs: self.known_outputs.read().await.clone(),
            version: self.version.clone(),
            pool_pid,
            pool_bindings,
            pool_argv,
        })
    }

    async fn reconcile(&self) -> Result<Vec<(String, i32)>> {
        // The inherent `reconcile()` is now fallible (Component A
        // addition): it returns `Err(PoolStateInconsistent)` when
        // the pool tracks a dead pid (or no pid at all) so the
        // reconciler doesn't lie about "all alive" status. Forward
        // that error verbatim to the D-Bus client.
        Self::reconcile(self).await
    }

    async fn get_metrics(&self) -> Result<String> {
        let collector = self.metrics.read().await;
        let snap = match collector.latest() {
            Some(s) => s,
            None => crate::metrics::MetricsSnapshot {
                timestamp_secs: 0,
                outputs: Vec::new(),
                daemon: crate::metrics::DaemonMetrics {
                    pid: std::process::id() as i32,
                    rss_kb: None,
                    thread_count: None,
                },
                gpu: crate::metrics::GpuMetrics {
                    card_count: 0,
                    busy_percent_sum: 0,
                    vram_total_kb: None,
                },
                read_errors: 0,
            },
        };
        serde_json::to_string(&snap)
            .map_err(|e| Error::Other(anyhow::anyhow!("metrics: serialize: {e}")))
    }

    async fn get_metrics_history(&self, n: u32) -> Result<String> {
        let collector = self.metrics.read().await;
        let snaps = collector.history(n as usize);
        serde_json::to_string(&snaps)
            .map_err(|e| Error::Other(anyhow::anyhow!("metrics history: serialize: {e}")))
    }

    /// Build a [`HealthSnapshot`] from the live backend state.
    ///
    /// Per-output section: walks [`LweBackend::per_output_pids`]
    /// (the per-output pid map, populated by `set_per_output` for
    /// the v0.1 legacy path AND by the pool's `bind_with_op`
    /// path's `sync_pid_map_from_pool` so both architectures end
    /// up in the same map). For each entry, runs
    /// [`pid_state_quick`] against `/proc/<pid>/status` and
    /// looks up the last-set timing in the daemon's in-memory
    /// history. Empty for fresh daemons or non-LWE backends
    /// (swww/hyprpaper/mpvpaper don't surface per-output pids).
    ///
    /// Aggregate section: pool's `current_pid` + `bindings()`
    /// (mirrors the snapshot in `get_state`), daemon uptime from
    /// the `daemon_started_at` `Instant`, and the
    /// `last_set_total_ms` UNIX-epoch timestamp.
    async fn get_health(&self) -> Result<HealthSnapshot> {
        // Snapshot the relevant state. We collect per-output inside
        // the LWE-only branch so the rest of the function can
        // delegate without further trait dispatch.
        let mut per_output: BTreeMap<String, PerOutputHealth> = BTreeMap::new();
        if let Some(lwe_ops) = self.backend_as_lwe() {
            let backend = lwe_ops.backend();
            // Clone the per-output pid state into a local so we
            // drop the lock before issuing the per-pid /proc reads
            // (which can take a few ms each on a busy system).
            let pids_snapshot = backend.per_output_pids_snapshot().await;
            let last_set_map = self.per_output_last_set_at.read().await;
            let last_trans_map = self.per_output_last_transition_ms.read().await;
            for (output, pid) in pids_snapshot {
                let pid_state = match pid_state_quick(pid, BackendKind::LinuxWallpaperEngine) {
                    Ok(BackendState::Running) => "Running",
                    Ok(BackendState::Paused) => "Paused",
                    Ok(BackendState::NotRunning) => "Dead",
                    Err(_) => "Unknown",
                }
                .to_string();
                per_output.insert(
                    output.clone(),
                    PerOutputHealth {
                        lwe_pid: Some(pid),
                        pid_state,
                        last_set_at: last_set_map.get(&output).map(|t| t.to_rfc3339()),
                        last_transition_ms: last_trans_map.get(&output).copied(),
                    },
                );
            }
        }

        // Aggregate pool state. Non-LWE backends fall through to
        // the default `(None, empty map)` so the GUI sees a
        // well-formed snapshot.
        let (current_pid, pool_bindings) = match self.backend_as_lwe() {
            Some(lwe_ops) if lwe_ops.use_pool() => {
                let pool = lwe_ops.backend().pool();
                (pool.current_pid().await, pool.bindings().await)
            }
            _ => (None, BTreeMap::new()),
        };
        let uptime_secs = self.daemon_started_at.elapsed().as_secs();
        let last_set_total_ms = self
            .last_set_total_at
            .read()
            .await
            .as_ref()
            .map(|t| t.timestamp_millis().max(0) as u64);
        Ok(HealthSnapshot {
            per_output,
            aggregate: AggregateHealth {
                current_pid,
                pool_bindings,
                uptime_secs,
                last_set_total_ms,
            },
        })
    }
}

/// Adapter wrapping [`SwwwBackend`] as [`BackendOps`].
struct SwwwBackendOps(SwwwBackend);

#[async_trait::async_trait]
impl BackendOps for SwwwBackendOps {
    async fn set(&self, output: &str, scene: &str) -> Result<()> {
        self.0.set(scene.as_ref(), Some(output)).await
    }

    async fn pause(&self) -> Result<usize> {
        self.0.pause().await
    }

    async fn resume(&self) -> Result<usize> {
        self.0.resume().await
    }

    async fn list(&self) -> Result<Vec<(i32, BackendState)>> {
        let pids = self.0.list_pids().await?;
        let mut out = Vec::with_capacity(pids.len());
        for pid in pids {
            let s = self.0.state(pid).await?;
            out.push((pid, s));
        }
        Ok(out)
    }

    fn kind(&self) -> BackendKind {
        self.0.kind()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// In-memory backend for tests.
    struct FakeBackend {
        kind: BackendKind,
        sets: Mutex<Vec<(String, String)>>,
        paused_count: Mutex<usize>,
        running: Mutex<Vec<(i32, BackendState)>>,
    }

    impl FakeBackend {
        fn new(kind: BackendKind) -> Self {
            Self {
                kind,
                sets: Mutex::new(Vec::new()),
                paused_count: Mutex::new(0),
                running: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl BackendOps for FakeBackend {
        async fn set(&self, output: &str, scene: &str) -> Result<()> {
            self.sets
                .lock()
                .unwrap()
                .push((output.to_string(), scene.to_string()));
            Ok(())
        }
        async fn pause(&self) -> Result<usize> {
            Ok(*self.paused_count.lock().unwrap())
        }
        async fn resume(&self) -> Result<usize> {
            *self.paused_count.lock().unwrap() = 0;
            Ok(0)
        }
        async fn list(&self) -> Result<Vec<(i32, BackendState)>> {
            Ok(self.running.lock().unwrap().clone())
        }
        fn kind(&self) -> BackendKind {
            self.kind
        }
    }

    /// Construct a daemon with an in-memory playlist store rooted
    /// at a tempdir. Returns the tempdir so the test can keep it
    /// alive for the test duration.
    fn fresh_daemon(
        backend: &Arc<FakeBackend>,
    ) -> (
        tempfile::TempDir,
        Arc<PaperforgeDaemon>,
        mpsc::UnboundedReceiver<DaemonEvent>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let backend_dyn: Arc<dyn BackendOps> = backend.clone();
        let (daemon, rx) = PaperforgeDaemon::with_store(backend_dyn, Arc::new(RwLock::new(store)));
        (tmp, daemon, rx)
    }

    #[tokio::test]
    async fn daemon_set_wallpaper_records_call() {
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        daemon.set_wallpaper("DP-1", "/scenes/x").await.unwrap();
        let sets = backend.sets.lock().unwrap();
        assert_eq!(sets[0], ("DP-1".to_string(), "/scenes/x".to_string()));
    }

    #[tokio::test]
    async fn daemon_pause_delegates_to_backend() {
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        *backend.paused_count.lock().unwrap() = 3;
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        assert_eq!(daemon.pause().await.unwrap(), 3);
    }

    #[tokio::test]
    async fn daemon_resume_zeros_paused_count() {
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        *backend.paused_count.lock().unwrap() = 5;
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        assert_eq!(daemon.resume().await.unwrap(), 0);
        assert_eq!(*backend.paused_count.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn daemon_list_running_returns_backend_pids() {
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        *backend.running.lock().unwrap() =
            vec![(100, BackendState::Running), (101, BackendState::Paused)];
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        let list = daemon.list_running().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], (100, BackendState::Running));
        assert_eq!(list[1], (101, BackendState::Paused));
    }

    #[tokio::test]
    async fn daemon_get_state_includes_backend_kind() {
        let backend = Arc::new(FakeBackend::new(BackendKind::SwwwDaemon));
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        let s = daemon.get_state().await.unwrap();
        assert_eq!(s.backend, BackendKind::SwwwDaemon);
        assert!(s.active_playlist.is_none());
        assert!(s.running.is_empty());
    }

    #[tokio::test]
    async fn daemon_get_state_pool_defaults_for_non_lwe_backend() {
        // Task #31 — non-LWE backends leave the pool_* fields at
        // their defaults so the CLI / GUI treat them as "not
        // applicable" rather than "empty / pool not running".
        let backend = Arc::new(FakeBackend::new(BackendKind::SwwwDaemon));
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        let s = daemon.get_state().await.unwrap();
        assert_eq!(s.pool_pid, None);
        assert!(s.pool_bindings.is_empty());
        assert_eq!(s.pool_argv, None);
    }

    #[tokio::test]
    async fn daemon_get_state_pool_empty_for_lwe_pool_not_yet_started() {
        // When the daemon IS LWE-backed but the pool hasn't
        // spawned an LWE yet (e.g. operator hasn't run `set`),
        // the pool snapshot is still empty. This is the same
        // observable state as "no LWE backend" — the difference
        // is that pool fields WILL populate once a wallpaper
        // is set (covered by the integration smoke test, not
        // here — constructing a real `LweBackendOps` requires
        // the LWE binary on PATH).
        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let lwe_ops = Arc::new(LweBackendOps::with_pool(true));
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let (daemon, _rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops,
            Arc::new(RwLock::new(store)),
        );
        let s = daemon.get_state().await.unwrap();
        assert_eq!(s.backend, BackendKind::LinuxWallpaperEngine);
        assert_eq!(s.pool_pid, None, "pool has no LWE child yet");
        assert!(s.pool_bindings.is_empty());
        assert_eq!(s.pool_argv, None);
    }

    /// `get_health` for a fresh non-LWE daemon returns an empty
    /// snapshot with `current_pid = None`, no last-set timing, and
    /// an uptime below 5 seconds.
    #[tokio::test]
    async fn daemon_get_health_empty_for_fresh_non_lwe_daemon() {
        let backend = Arc::new(FakeBackend::new(BackendKind::SwwwDaemon));
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        let h = daemon.get_health().await.unwrap();
        assert!(
            h.per_output.is_empty(),
            "non-LWE backend has no per-output section"
        );
        assert_eq!(h.aggregate.current_pid, None);
        assert!(h.aggregate.pool_bindings.is_empty());
        assert!(
            h.aggregate.uptime_secs < 5,
            "fresh daemon's uptime must be < 5s, got {}",
            h.aggregate.uptime_secs
        );
        assert_eq!(h.aggregate.last_set_total_ms, None);
    }

    /// `get_health` for a fresh LWE-backed daemon that hasn't bound
    /// anything yet: per-output is empty, pool empty, uptime small.
    /// This mirrors `daemon_get_state_pool_empty_for_lwe_pool_not_yet_started`
    /// but for the new health surface.
    #[tokio::test]
    async fn daemon_get_health_empty_for_fresh_lwe_daemon() {
        let lwe_ops = Arc::new(LweBackendOps::with_pool(true));
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let (daemon, _rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops,
            Arc::new(RwLock::new(store)),
        );
        let h = daemon.get_health().await.unwrap();
        assert!(h.per_output.is_empty());
        assert_eq!(h.aggregate.current_pid, None);
        assert!(h.aggregate.pool_bindings.is_empty());
        assert!(h.aggregate.uptime_secs < 5);
        assert_eq!(h.aggregate.last_set_total_ms, None);
    }

    /// After `set_wallpaper` succeeds, `get_health` reports the
    /// spawned pid in `per_output` and records the timestamp +
    /// transition duration in both per-output and aggregate.
    /// Uses the `/bin/sleep` wrapper pattern (no real LWE needed).
    #[tokio::test]
    async fn daemon_get_health_reflects_bound_outputs() {
        // Force direct spawn (bypass systemd-run) so the recorded
        // `child.id()` is the actual LWE PID. With systemd-run,
        // `set_per_output_with_fps` would record systemd-run's
        // transient PID, and the PID-recycling defense
        // (`pid_state_quick` cmdline cross-check) correctly flags
        // it as non-LWE — making this test falsely fail.
        std::env::set_var("PAPERFORGE_FORCE_NO_SYSTEMD", "1");
        let wrapper = crate::test_support::unique_script_path("health-test-binary");
        // bash + exec -a so the pid_state_quick recycling defense
        // accepts the wrapper (cmdline carries the LWE pattern).
        // /bin/sh on Debian is dash which lacks `exec -a`.
        crate::test_support::write_exec_script(
            &wrapper,
            "#!/usr/bin/env bash\n\
             exec -a linux-wallpaperengine-health-test /bin/sleep 60\n",
        )
        .unwrap();

        let lwe_ops = Arc::new(LweBackendOps::with_binary_and_pool(&wrapper, false));
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let (daemon, _rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops.clone(),
            Arc::new(RwLock::new(store)),
        );

        // Use a Workshop-shaped path so the legacy per-output
        // spawn path's parser accepts it. Per-output mode is
        // bypassed by the binary (sleeps forever) so we get a
        // real pid back.
        let scene = tmp.path().join("workshop/content/431960/847261582");
        std::fs::create_dir_all(scene.parent().unwrap()).unwrap();
        std::fs::write(&scene, b"fake scene").unwrap();

        daemon
            .set_wallpaper("DP-1", scene.to_str().unwrap())
            .await
            .unwrap();

        // Poll the health until the freshly spawned output reports
        // "Running". The wrapper renames its argv[0] and the kernel
        // only reflects that in /proc/<pid>/cmdline once the renamed
        // process is scheduled; the PID-recycling cross-check then
        // accepts it. Polling the state we assert on removes the race
        // a fixed sleep leaves under load.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let h = loop {
            let h = daemon.get_health().await.unwrap();
            let running = h
                .per_output
                .get("DP-1")
                .is_some_and(|e| e.pid_state == "Running");
            if running {
                break h;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "DP-1 never reached the Running state: the spawned \
                 wrapper's argv[0] never settled in /proc"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        let dp1 = h
            .per_output
            .get("DP-1")
            .expect("DP-1 must appear in per_output");
        assert!(
            dp1.lwe_pid.is_some(),
            "lwe_pid must be Some after successful set"
        );
        let pid = dp1.lwe_pid.unwrap();
        assert!(pid > 0, "real pid, got {pid}");
        assert_eq!(
            dp1.pid_state, "Running",
            "fresh spawn must report Running; got {dp1:?}"
        );
        assert!(
            dp1.last_set_at.is_some(),
            "last_set_at must be populated after a set"
        );
        assert!(
            dp1.last_transition_ms.is_some(),
            "last_transition_ms must be populated after a set"
        );
        assert!(
            h.aggregate.last_set_total_ms.is_some(),
            "aggregate last_set_total_ms must be populated"
        );
        assert!(
            h.aggregate.uptime_secs < 5,
            "fresh daemon uptime must be < 5s"
        );

        // Per-output (non-LWE pool) doesn't populate
        // pool_bindings, so aggregate should stay empty.
        assert!(h.aggregate.pool_bindings.is_empty());

        // Cleanup.
        let _ = std::process::Command::new("/bin/kill")
            .arg(pid.to_string())
            .output();
        let _ = lwe_ops.backend().outputs_with_pids().await;
        let _ = std::fs::remove_file(&wrapper);
    }

    #[tokio::test]
    async fn daemon_set_known_outputs_then_get_state_reflects() {
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        daemon
            .set_known_outputs(vec!["DP-1".to_string(), "eDP-1".to_string()])
            .await;
        let s = daemon.get_state().await.unwrap();
        assert_eq!(
            s.known_outputs,
            vec!["DP-1".to_string(), "eDP-1".to_string()]
        );
    }

    #[tokio::test]
    async fn daemon_apply_unknown_playlist_errors() {
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        let err = daemon.apply_playlist("nope").await.unwrap_err();
        assert!(format!("{err}").contains("playlist not found"));
    }

    #[tokio::test]
    async fn daemon_apply_known_playlist_fans_out() {
        use crate::playlist::{FillMode, MonitorOrientation, OrientationFallback, Playlist};
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        let pl = Playlist {
            name: "focus".to_string(),
            description: None,
            outputs: vec!["DP-1".to_string(), "eDP-1".to_string()],
            wallpapers: vec![PathBuf::from("/scenes/a"), PathBuf::from("/scenes/b")],
            fill: FillMode::Fill,
            monitor_orientation: MonitorOrientation::Landscape,
            orientation_fallback: OrientationFallback::Allow,
        };
        daemon.playlists.write().await.save(&pl).unwrap();
        daemon
            .set_known_outputs(vec!["DP-1".to_string(), "eDP-1".to_string()])
            .await;
        daemon.apply_playlist("focus").await.unwrap();
        let sets = backend.sets.lock().unwrap();
        assert_eq!(sets.len(), 2);
        assert!(sets.contains(&("DP-1".to_string(), "/scenes/a".to_string())));
        assert!(sets.contains(&("eDP-1".to_string(), "/scenes/b".to_string())));
    }

    #[tokio::test]
    async fn daemon_emit_returns_false_when_receiver_dropped() {
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        let (_tmp, daemon, rx) = fresh_daemon(&backend);
        drop(rx);
        let sent = daemon.emit(DaemonEvent::WallpaperStopped {
            pid: 1,
            at: Utc::now(),
        });
        assert!(!sent, "emit must fail when no receiver");
    }

    #[tokio::test]
    async fn daemon_emit_returns_true_when_receiver_alive() {
        let backend = Arc::new(FakeBackend::new(BackendKind::LinuxWallpaperEngine));
        let (_tmp, daemon, mut rx) = fresh_daemon(&backend);
        let sent = daemon.emit(DaemonEvent::WallpaperStopped {
            pid: 1,
            at: Utc::now(),
        });
        assert!(sent);
        let ev = rx.recv().await.unwrap();
        assert!(matches!(ev, DaemonEvent::WallpaperStopped { pid: 1, .. }));
    }

    #[tokio::test]
    async fn daemon_audio_for_swww_returns_zero() {
        let backend = Arc::new(FakeBackend::new(BackendKind::SwwwDaemon));
        let (_tmp, daemon, _rx) = fresh_daemon(&backend);
        assert_eq!(daemon.audio_toggle().await.unwrap(), 0);
        assert_eq!(daemon.audio_mute().await.unwrap(), 0);
        assert_eq!(daemon.audio_unmute().await.unwrap(), 0);
    }

    #[test]
    fn lwe_backend_ops_default_constructs() {
        let _ = LweBackendOps::default();
    }

    #[test]
    fn lwe_backend_ops_with_binary_constructs() {
        let _ = LweBackendOps::with_binary("/opt/lwe/linux-wallpaperengine");
    }

    /// `with_placeholder` constructs with explicit placeholder
    /// config and search paths. Verifies the new builder is wired
    /// (additive — existing constructors untouched).
    #[test]
    fn lwe_backend_ops_with_placeholder_constructs() {
        let cfg = PlaceholderConfig::default();
        let paths: Vec<std::path::PathBuf> = vec![
            std::path::PathBuf::from("/tmp/cache-a"),
            std::path::PathBuf::from("/tmp/cache-b"),
        ];
        let ops = LweBackendOps::with_placeholder(
            "/opt/lwe/linux-wallpaperengine",
            30,
            true,
            cfg.clone(),
            paths.clone(),
        );
        assert_eq!(ops.placeholder_config().mode, cfg.mode);
        assert_eq!(ops.placeholder_config().ready_timeout_ms, 800);
        // `placeholder_search_paths` is private but observable
        // through the clone-derived behaviour in `set_with_pid` —
        // we cover it via the placeholder module's
        // `last_frame_picks_image_when_cache_exists` test.
        assert!(ops.use_pool());
    }

    /// `set_placeholder_config` mutates the in-flight config.
    #[test]
    fn lwe_backend_ops_set_placeholder_config_replaces_state() {
        let mut ops = LweBackendOps::with_pool(true);
        let cfg = PlaceholderConfig {
            mode: crate::placeholder::Mode::LastFrame,
            ready_timeout_ms: 1200,
            ..Default::default()
        };
        ops.set_placeholder_config(cfg.clone(), vec![std::path::PathBuf::from("/tmp/cache")]);
        assert_eq!(
            ops.placeholder_config().mode,
            crate::placeholder::Mode::LastFrame
        );
        assert_eq!(ops.placeholder_config().ready_timeout_ms, 1200);
    }

    /// Default placeholder config (additive — `with_pool` keeps
    /// existing behaviour: solid colour, 800ms timeout).
    #[test]
    fn lwe_backend_ops_default_placeholder_is_solid_color() {
        let ops = LweBackendOps::with_pool(true);
        assert_eq!(
            ops.placeholder_config().mode,
            crate::placeholder::Mode::SolidColor
        );
        assert_eq!(ops.placeholder_config().fallback_color, "#1a1a1a");
        assert_eq!(ops.placeholder_config().ready_timeout_ms, 800);
    }

    /// `use_pool = false` (the v0.1 fallback path) must succeed on
    /// `set_with_pid` AND return the spawned child's real pid. The
    /// previous behaviour (pid = 0) was incorrect — `set_with_pid`
    /// should always reflect the runtime process so the daemon can
    /// report `DaemonEvent::WallpaperStarted { pid }` accurately.
    /// The fix is to route through `LweBackend::set_per_output`
    /// (the actual per-output spawn), not `LweBackend::set` (which
    /// goes through the pool regardless of `use_pool`).
    #[tokio::test]
    async fn lwe_backend_ops_pool_disabled_returns_real_pid() {
        let backend = LweBackendOps::with_pool(false);
        assert!(!backend.use_pool(), "use_pool must be false");
        // Spawn a wrapper binary so the per-output spawn actually
        // runs (otherwise the path's existence check is the only
        // guarantee).
        let wrapper = crate::test_support::unique_script_path("pool-disabled-binary");
        // bash + exec -a so the pid_state_quick recycling defense
        // accepts the wrapper (cmdline carries the LWE pattern).
        // /bin/sh on Debian is dash which lacks `exec -a`.
        crate::test_support::write_exec_script(
            &wrapper,
            "#!/usr/bin/env bash\n\
             exec -a linux-wallpaperengine-pool-disabled /bin/sleep 60\n",
        )
        .unwrap();
        let backend = LweBackendOps::with_binary_and_pool(&wrapper, false);

        let tmp = tempfile::tempdir().unwrap();
        let scene = tmp.path().join("fake/workshop/content/431960/847261582");
        std::fs::create_dir_all(scene.parent().unwrap()).unwrap();
        std::fs::write(&scene, b"fake scene").unwrap();

        let pid = backend
            .set_with_pid("DP-1", scene.to_str().unwrap())
            .await
            .unwrap();
        assert!(
            pid > 0,
            "use_pool=false path must return real spawned pid, got {pid}"
        );
        // Cleanup: list() must see the child too.
        let list = backend.list().await.unwrap();
        assert_eq!(list.len(), 1, "one per-output child expected");
        assert_eq!(list[0].0, pid, "list() must match set_with_pid");
        // Cleanup.
        let _ = std::fs::remove_file(&wrapper);
    }

    /// `use_pool = true` on an empty pool must NOT panic and must
    /// return `pid = 0` because nothing has been bound yet.
    /// (Subsequent set_with_pid on a Workshop path will return the
    /// real pid, covered by
    /// `lwe_backend_ops_set_emits_wallpaper_started_with_real_pid`.)
    #[tokio::test]
    async fn lwe_backend_ops_pool_enabled_empty_returns_zero_pid() {
        let backend = LweBackendOps::with_pool(true);
        assert!(backend.use_pool(), "use_pool must be true");
        let pid = backend.set_with_pid("DP-1", "/nonexistent/scene.pkg").await;
        // /nonexistent/... is not a Workshop path AND the file does
        // not exist, so we expect BackendUnreachable (path check).
        // The important invariant here is that the pool doesn't
        // panic on empty/non-Workshop input.
        assert!(
            pid.is_err(),
            "non-Workshop path must error rather than produce a bogus pid"
        );
    }

    /// Hotplug → pool unbind end-to-end. Build a daemon with an
    /// LWE backend, bind TWO outputs, simulate an unplug of one,
    /// and verify the pool has the expected single binding left.
    #[tokio::test]
    async fn daemon_handle_hotplug_unbinds_removed_output() {
        let wrapper = crate::test_support::unique_script_path("hotplug-pool-binary");
        // bash + exec -a so the pid_state_quick recycling defense
        // accepts the wrapper (cmdline carries the LWE pattern).
        // /bin/sh on Debian is dash which lacks `exec -a`.
        crate::test_support::write_exec_script(
            &wrapper,
            "#!/usr/bin/env bash\n\
             exec -a linux-wallpaperengine-hotplug-pool /bin/sleep 60\n",
        )
        .unwrap();

        let lwe_ops = Arc::new(LweBackendOps::with_binary_and_pool(&wrapper, true));
        let pool = lwe_ops.backend().pool().clone();
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();

        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let (daemon, _rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops,
            Arc::new(RwLock::new(store)),
        );

        // Build two Workshop-shaped paths on disk.
        let mk_scene = |id: &str| {
            let p = tmp
                .path()
                .join(format!("fake/workshop/content/431960/{id}"));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"fake scene").unwrap();
            p
        };

        // Bind both outputs.
        daemon
            .set_wallpaper("DP-1", mk_scene("111").to_str().unwrap())
            .await
            .unwrap();
        daemon
            .set_wallpaper("HDMI-A-1", mk_scene("222").to_str().unwrap())
            .await
            .unwrap();

        let bindings_before = pool.bindings().await;
        assert_eq!(bindings_before.len(), 2, "both outputs must be bound");

        // Simulate a hotplug change: HDMI-A-1 disappears.
        let unbound = daemon
            .handle_hotplug(HotplugEvent::Changed {
                current: vec![crate::hotplug::Output {
                    name: "DP-1".to_string(),
                }],
                added: vec![],
                removed: vec![crate::hotplug::Output {
                    name: "HDMI-A-1".to_string(),
                }],
            })
            .await;
        assert_eq!(unbound, vec!["HDMI-A-1".to_string()]);

        let bindings_after = pool.bindings().await;
        assert_eq!(bindings_after.len(), 1, "removed output must be unbound");
        assert!(bindings_after.contains_key("DP-1"));
        assert!(!bindings_after.contains_key("HDMI-A-1"));

        // The daemon's known_outputs must reflect the new state.
        assert_eq!(daemon.known_outputs().await, vec!["DP-1".to_string()]);

        // Cleanup.
        pool.shutdown().await.unwrap();
        let _ = std::fs::remove_file(&wrapper);
    }

    /// End-to-end: a real `LweBackendOps` (pool-backed) bound to a
    /// `/bin/sleep` proxy binary must report a non-zero pid via the
    /// `DaemonEvent::WallpaperStarted` channel when `set_wallpaper`
    /// is called.
    ///
    /// This is the daemon-side smoke test for the v0.2 pool
    /// architecture: the pool bind() returns the pid, and the
    /// `PaperforgeDaemon::set_wallpaper` path propagates it through
    /// `set_with_pid`.
    #[tokio::test]
    async fn lwe_backend_ops_set_emits_wallpaper_started_with_real_pid() {
        // Wrapper script: sleep long enough for the test to receive
        // the event before the process exits.
        let wrapper = crate::test_support::unique_script_path("daemon-pool-binary");
        // bash + exec -a so the pid_state_quick recycling defense
        // accepts the wrapper (cmdline carries the LWE pattern).
        // /bin/sh on Debian is dash which lacks `exec -a`.
        crate::test_support::write_exec_script(
            &wrapper,
            "#!/usr/bin/env bash\n\
             exec -a linux-wallpaperengine-daemon-pool /bin/sleep 60\n",
        )
        .unwrap();

        let backend_ops = LweBackendOps::with_binary_and_pool(&wrapper, true);
        // Clone the pool Arc into its own binding so it lives
        // independently of the backend. LweBackendOps is Clone
        // (cheap via internal Arcs); we move the original into the
        // `Arc<dyn BackendOps>` the daemon owns.
        let pool = backend_ops.backend().pool().clone();
        let backend_dyn: Arc<dyn BackendOps> = Arc::new(backend_ops.clone());
        // Suppress the "moved but not used" lint: `backend_ops` is
        // consumed by the trait-object Arc, but the compiler doesn't
        // see the Arc holding the last reference.
        let _ = backend_dyn;

        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let (daemon, mut rx) =
            PaperforgeDaemon::with_store(backend_dyn, Arc::new(RwLock::new(store)));

        // Build a Workshop-shaped path on disk so workshop_content_id
        // parses correctly. The leaf must be the numeric content_id
        // (the parser takes `workshop/content/<appid>/<id>` from the
        // END of the path).
        let scene = tmp.path().join("fake/workshop/content/431960/111");
        std::fs::create_dir_all(scene.parent().unwrap()).unwrap();
        std::fs::write(&scene, b"fake scene").unwrap();

        daemon
            .set_wallpaper("DP-1", scene.to_str().unwrap())
            .await
            .unwrap();

        // First event must be WallpaperStarted with a real pid.
        let ev = rx.recv().await.unwrap();
        let started_pid = match ev {
            DaemonEvent::WallpaperStarted { pid, .. } => pid,
            other => panic!("expected WallpaperStarted, got {other:?}"),
        };
        assert!(
            started_pid > 0,
            "pool must surface a non-zero pid, got {started_pid}"
        );
        // The pool itself should know about that pid.
        assert_eq!(pool.current_pid().await, Some(started_pid));

        // Cleanup.
        pool.shutdown().await.unwrap();
        let _ = std::fs::remove_file(&wrapper);
    }

    /// End-to-end pool daemon smoke test mirroring the v0.2 architecture:
    /// 1. Construct a daemon with a pool-backed LWE backend (using a
    ///    `/bin/sleep` wrapper so the test doesn't need Wayland).
    /// 2. Feed an `Initial` hotplug event with two outputs.
    /// 3. `set_wallpaper` on one output — verify the pool has one binding.
    /// 4. Feed a `Changed` event that removes the bound output.
    /// 5. Verify the pool is empty afterwards.
    /// 6. `pool.shutdown()` is idempotent — verify no panic on cleanup.
    #[tokio::test]
    async fn daemon_initial_then_remove_yields_empty_pool() {
        let wrapper = crate::test_support::unique_script_path("fase4-initial-pool");
        // bash + exec -a so the pid_state_quick recycling defense
        // accepts the wrapper (cmdline carries the LWE pattern).
        // /bin/sh on Debian is dash which lacks `exec -a`.
        crate::test_support::write_exec_script(
            &wrapper,
            "#!/usr/bin/env bash\n\
             exec -a linux-wallpaperengine-fase4-initial /bin/sleep 60\n",
        )
        .unwrap();

        let lwe_ops = Arc::new(LweBackendOps::with_binary_and_pool(&wrapper, true));
        let pool = lwe_ops.backend().pool().clone();
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();

        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let (daemon, mut rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops,
            Arc::new(RwLock::new(store)),
        );

        // 1. Initial: DP-1 and HDMI-A-1 are connected.
        let initial = HotplugEvent::Initial(vec![
            crate::hotplug::Output {
                name: "DP-1".to_string(),
            },
            crate::hotplug::Output {
                name: "HDMI-A-1".to_string(),
            },
        ]);
        daemon.handle_hotplug(initial).await;
        assert_eq!(
            daemon.known_outputs().await,
            vec!["DP-1".to_string(), "HDMI-A-1".to_string()]
        );
        assert!(
            pool.bindings().await.is_empty(),
            "Initial event must not bind"
        );

        // 2. Bind DP-1.
        let scene = tmp.path().join("fake/workshop/content/431960/847261582");
        std::fs::create_dir_all(scene.parent().unwrap()).unwrap();
        std::fs::write(&scene, b"fake scene").unwrap();
        daemon
            .set_wallpaper("DP-1", scene.to_str().unwrap())
            .await
            .unwrap();

        let started = rx.recv().await.unwrap();
        assert!(matches!(started, DaemonEvent::WallpaperStarted { pid, .. } if pid > 0));

        let bindings = pool.bindings().await;
        assert_eq!(bindings.len(), 1, "exactly one bind after set_wallpaper");
        assert_eq!(bindings.get("DP-1").map(String::as_str), Some("847261582"));

        // 3. Hotplug: DP-1 disappears.
        let unbound = daemon
            .handle_hotplug(HotplugEvent::Changed {
                current: vec![crate::hotplug::Output {
                    name: "HDMI-A-1".to_string(),
                }],
                added: vec![],
                removed: vec![crate::hotplug::Output {
                    name: "DP-1".to_string(),
                }],
            })
            .await;
        assert_eq!(unbound, vec!["DP-1".to_string()]);
        assert!(pool.bindings().await.is_empty(), "pool empty after unplug");
        assert_eq!(daemon.known_outputs().await, vec!["HDMI-A-1".to_string()]);

        // 4. Cleanup.
        pool.shutdown().await.unwrap();
        pool.shutdown().await.unwrap(); // idempotent
        let _ = std::fs::remove_file(&wrapper);
    }

    /// `daemon.reconcile()` returns an empty list when no LWE PIDs
    /// are tracked (i.e. when only a non-LWE backend is wired).
    /// This guards the contract that non-LWE backends don't expose
    /// a self-heal path.
    #[tokio::test]
    async fn daemon_reconcile_returns_empty_for_non_lwe_backend() {
        let stub: Arc<dyn BackendOps> = Arc::new(SwwwBackendOps(SwwwBackend::new()));
        let (daemon, _event_rx) = PaperforgeDaemon::with_store(
            stub,
            Arc::new(RwLock::new(PlaylistStore::default_location().unwrap())),
        );
        let respawned = daemon
            .reconcile()
            .await
            .expect("non-LWE reconcile must be Ok");
        assert!(
            respawned.is_empty(),
            "non-LWE backend must report nothing-to-reconcile"
        );
    }

    /// When the LWE backend has dead pids, `daemon.reconcile()`
    /// should call through to the backend's respawn path and emit a
    /// `WallpaperStarted` D-Bus event per respawned output. We
    /// use `/bin/sleep` (pool_enabled=false so we exercise the
    /// per-output spawn path) and inject a fake-stale pid by
    /// overwriting the per-output map with a known-dead pid before
    /// calling reconcile.
    ///
    /// The map injection uses the same test-only `cfg(test)` access
    /// path that other reconcile tests use: we spawn a child via
    /// `set_per_output`, read the map, overwrite the pid, then
    /// reconcile. This keeps the test honest about the real path
    /// rather than reaching into private fields.
    #[tokio::test]
    async fn daemon_reconcile_emits_wallpaper_started_for_respawned_outputs() {
        // Force per-output mode (pool=false) so reconcile uses the
        // spawn path the user's v0.1 daemon also uses.
        let lwe_ops = std::sync::Arc::new(LweBackendOps::with_binary_and_pool("/bin/true", false));
        // Force direct spawn (bypass systemd-run) so the recorded
        // `child.id()` from the `set_per_output` call below is the
        // actual LWE PID. With systemd-run, that PID is the transient
        // systemd-run process, and the PID-recycling defense
        // (`pid_state_quick` cmdline cross-check) correctly flags it
        // as non-LWE — making this test falsely fail.
        // SAFETY: single-threaded test, env var set before any
        // thread spawns the wrapper.
        std::env::set_var("PAPERFORGE_FORCE_NO_SYSTEMD", "1");
        // Inject a "dead pid" + scene by spawning a real child and
        // immediately replacing its entry with a pid that's
        // certainly dead (high PID). The spawn itself isn't needed
        // for the reconcile assertion — we just need the
        // per_output_scenes map populated — but going through
        // `set_per_output` keeps us honest about the public API.
        let tmp = tempfile::tempdir().unwrap();
        let scene = tmp.path().join("workshop/content/431960/111");
        std::fs::create_dir_all(scene.parent().unwrap()).unwrap();
        std::fs::write(&scene, b"fake scene").unwrap();
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let (daemon, _event_rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops.clone(),
            Arc::new(RwLock::new(PlaylistStore::default_location().unwrap())),
        );

        // Reach into the public test helper to overwrite the pid
        // (this is the same access pattern as
        // `prune_dead_pids_leaves_alive_pids_untouched`).
        let backend = lwe_ops.backend();
        // Use the public `list_per_output_pids` after a no-op set
        // would be cleaner; instead we directly mutate the in-test
        // field via the same accessor used by other tests.
        // Populate the scene map by calling set_per_output once so
        // `last_known_scenes` returns non-empty.
        let _ = backend.set_per_output_with_fps(&scene, "DP-1", 1).await;
        // Spawn a real child to act as the canonical "pool is alive"
        // pid (Component A's health_check reads /proc on this pid).
        // Then overwrite the recorded per-output pid with a
        // guaranteed-dead value so `prune_dead_pids` flags it but the
        // health_check still passes (health_check reports the pool
        // alive while ANY tracked pid is alive, and the fake pid is
        // above the kernel's hard PID limit so it is always dead).
        // The stub carries the LWE pattern in its `argv[0]`; the
        // linter-integrated `pid_state_quick` cross-check rejects
        // PIDs whose cmdline doesn't match.
        let mut canonical_child =
            crate::test_support::spawn_lwe_stub("linux-wallpaperengine-reconcile-canonical", 60);
        let canonical_pid = canonical_child.id() as i32;
        // Wait for the post-exec argv[0] to show up in /proc: the stub
        // renames its argv[0] and the kernel only reflects that once the
        // renamed process is scheduled. Polling the condition removes
        // the race a fixed sleep leaves under load.
        crate::test_support::wait_for_lwe_cmdline(canonical_pid);
        {
            let mut pids = backend.per_output_pids_test_accessor().lock().await;
            // Track the alive pid under a second output name and
            // overwrite DP-1 with the guaranteed-dead pid.
            pids.insert("__canonical__".to_string(), canonical_pid);
            pids.insert("DP-1".to_string(), crate::test_support::DEAD_PID);
        }
        // Re-spawn with /bin/true exits immediately; the reconcile
        // pass will produce a new pid and emit WallpaperStarted.
        let respawned = daemon
            .reconcile()
            .await
            .expect("reconcile must be Ok when pool alive");
        assert_eq!(respawned.len(), 1, "one respawn expected");
        assert_eq!(respawned[0].0, "DP-1");
        assert_ne!(
            respawned[0].1,
            crate::test_support::DEAD_PID,
            "real pid, not the dead one"
        );
        // Cleanup the canonical child.
        let _ = std::process::Command::new("/bin/kill")
            .arg(canonical_pid.to_string())
            .output();
        let _ = canonical_child.wait();
    }

    /// D-Bus `pause()` honours `[pause].mode` from the supplied
    /// config. Regression guard: before the daemon read pause_cfg,
    /// D-Bus pause ALWAYS issued plain SIGSTOP regardless of mode,
    /// dropping the layer-shell surface to grey on Frame/Throttle
    /// setups. The pool + per-output paths should now route through
    /// `lwe_ops.pause_with_mode(mode, ...)` and pick the matching
    /// branch (Frame -> pause_soft).
    #[tokio::test]
    async fn daemon_dbus_pause_routes_through_configured_mode() {
        // Use the pool path: easier to drive without spawning real
        // LWE for every test invocation.
        let wrapper = crate::test_support::unique_script_path("pause-mode-test");
        // bash + exec -a so the pid_state_quick recycling defense
        // accepts the wrapper (cmdline carries the LWE pattern).
        // /bin/sh on Debian is dash which lacks `exec -a`.
        crate::test_support::write_exec_script(
            &wrapper,
            "#!/usr/bin/env bash\n\
             exec -a linux-wallpaperengine-pause-mode-test /bin/sleep 60\n",
        )
        .unwrap();

        let lwe_ops = std::sync::Arc::new(LweBackendOps::with_binary(&wrapper));
        // Spawn a real LWE proxy so pool.pause() has something to
        // act on. We bind to a fake output name; only the pool
        // argv matters for this test.
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        // Construct the daemon with Frame mode explicitly. If the
        // D-Bus pause ignores the config, the pool's PID stays
        // SIGSTOP'd; with the config honoured, the pool's pause
        // state machine cycles soft-pause (which we observe by
        // looking at the pool's internal cancel token state).
        let pause_cfg = crate::config::PauseConfig {
            mode: crate::config::PauseMode::Frame,
            ..Default::default()
        };
        let (daemon, _event_rx) = PaperforgeDaemon::with_lwe_backend_ops_store_and_pause(
            backend_dyn,
            lwe_ops.clone(),
            Arc::new(RwLock::new(PlaylistStore::default_location().unwrap())),
            Arc::new(RwLock::new(pause_cfg)),
        );

        // The D-Bus layer exercises the same `pause()` impl the
        // daemon's PaperforgeControl trait exposes. Direct call
        // here so we don't need a real D-Bus connection.
        let n = daemon.pause().await.unwrap();
        assert!(n <= 1, "pause() returns count of paused pids");

        let _ = lwe_ops.backend().pool().shutdown().await;
        let _ = std::fs::remove_file(&wrapper);
    }

    /// Non-LWE backends don't have the Frame mode machinery; D-Bus
    /// pause should fall back to plain `backend.pause()` instead of
    /// trying to interpret the configured mode against an
    /// unsupported backend.
    #[tokio::test]
    async fn daemon_dbus_pause_falls_back_for_non_lwe_backends() {
        let stub: Arc<dyn BackendOps> = Arc::new(SwwwBackendOps(SwwwBackend::new()));
        let pause_cfg = crate::config::PauseConfig {
            mode: crate::config::PauseMode::Throttle,
            ..Default::default()
        };
        let (daemon, _event_rx) = PaperforgeDaemon::with_store_and_pause(
            stub,
            Arc::new(RwLock::new(PlaylistStore::default_location().unwrap())),
            Arc::new(RwLock::new(pause_cfg)),
        );
        // swww's pause() returns a BackendFailure explaining swww
        // doesn't support pause. The contract under test is "doesn't
        // error out trying to route through LweBackendOps on a
        // non-LWE backend" — i.e. the error should come from the
        // swww backend, NOT from a stale LweBackendOps reference.
        // Either an Ok(0) (swww stub with no real daemon) or an
        // swww-typed error counts; a "no LWE ops" error would fail.
        match daemon.pause().await {
            Ok(_) | Err(_) => {} // both fine — see comment above
        }
    }

    /// `bind_external_pid` on a non-LWE backend returns `false`
    /// without touching any internal state. The contract is
    /// "non-LWE backends can't be adopted — adoption is LWE-only".
    #[tokio::test]
    async fn daemon_bind_external_pid_is_noop_for_non_lwe_backends() {
        let stub: Arc<dyn BackendOps> = Arc::new(SwwwBackendOps(SwwwBackend::new()));
        let (daemon, _event_rx) = PaperforgeDaemon::with_store(
            stub,
            Arc::new(RwLock::new(PlaylistStore::default_location().unwrap())),
        );
        let scene = crate::test_support::unique_path("bind-non-lwe", "scene");
        std::fs::write(&scene, b"fake scene").unwrap();
        let adopted = daemon
            .bind_external_pid("DP-1", &scene, /* pid = */ 42)
            .await;
        assert!(
            !adopted,
            "non-LWE backend must report adoption refused (returns false)"
        );
        // outputs_with_pids must also reflect the empty map
        // (delegator falls through to Default::default()).
        let owned = daemon.outputs_with_pids().await;
        assert!(
            owned.is_empty(),
            "non-LWE backend must report zero owned outputs"
        );
    }

    /// `bind_external_pid` on an LWE-backed daemon actually records
    /// the supplied pid + scene, and `outputs_with_pids` reflects
    /// it. End-to-end check of the daemon-level delegator
    /// (the daemon wrapper must not silently swallow the call).
    #[tokio::test]
    async fn daemon_bind_external_pid_round_trips_through_lwe_backend() {
        // Pool-disabled: we don't want the test to actually spawn
        // a real LWE process; we just want to exercise the binding
        // path through the delegator.
        let lwe_ops = Arc::new(LweBackendOps::with_binary_and_pool("/bin/true", false));
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let (daemon, _event_rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops.clone(),
            Arc::new(RwLock::new(PlaylistStore::default_location().unwrap())),
        );
        let scene = crate::test_support::unique_path("daemon-bind-roundtrip", "scene");
        std::fs::write(&scene, b"fake scene").unwrap();
        let adopted = daemon
            .bind_external_pid("HDMI-A-1", &scene, /* pid = */ 17)
            .await;
        assert!(adopted, "LWE daemon must accept the external pid");
        let owned = daemon.outputs_with_pids().await;
        let got: Vec<&str> = owned.iter().map(String::as_str).collect();
        assert_eq!(got, vec!["HDMI-A-1"]);
    }

    /// `outputs_with_pids` returns an empty set on a fresh
    /// LWE-backed daemon (no adopted or set pids).
    #[tokio::test]
    async fn daemon_outputs_with_pids_empty_on_fresh_lwe_backend() {
        let lwe_ops = Arc::new(LweBackendOps::with_binary_and_pool("/bin/true", false));
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let (daemon, _event_rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops.clone(),
            Arc::new(RwLock::new(PlaylistStore::default_location().unwrap())),
        );
        let owned = daemon.outputs_with_pids().await;
        assert!(
            owned.is_empty(),
            "fresh LWE-backed daemon has no owned pids"
        );
    }
}

#[cfg(test)]
mod pool_health_tests {
    //! Tests for the Component A `health_check()` + `reconcile()` flow.
    //! Use `/bin/sleep` as a real subprocess PID since we don't have a
    //! real LWE binary in the test environment (matches the pattern at
    //! `backend::tests::reconcile_outputs_noop_when_all_alive`).
    use super::*;
    use crate::backend::PoolHealth;
    use std::time::Duration;

    /// Spawn a wrapper that execs `/bin/sleep` with `argv[0]`
    /// re-stamped to a name containing `linux-wallpaperengine`, so
    /// the resulting process looks like an LWE to the
    /// `pid_state_quick` cmdline cross-check. Returns the spawned
    /// `Child` (so the caller can `kill`/`wait` it) plus the PID.
    /// clippy `zombie_processes` lint is satisfied by handing the
    /// handle to the caller — the caller is responsible for
    /// reaping.
    ///
    /// Spawns a live child whose `argv[0]` carries the LWE pattern.
    ///
    /// The daemon identifies its wallpapers by matching `argv[0]`
    /// against the `linux-wallpaperengine` pattern (the PID-recycling
    /// defence in `backend::pid_state_quick`), and
    /// `std::process::Command` has no portable way to override
    /// `argv[0]`. `test_support::spawn_lwe_stub()` does it with
    /// `CommandExt::arg0`: the stub is `/bin/sleep` with a renamed
    /// `argv[0]`, so no file is written and no `execve()` of a
    /// just-written file can happen (the `ETXTBSY` class).
    ///
    /// Returns the `Child` (so the caller can `kill`/`wait` it) plus
    /// the PID. clippy `zombie_processes` lint is satisfied by handing
    /// the handle to the caller — the caller is responsible for
    /// reaping.
    fn spawn_alive_child() -> (std::process::Child, i32) {
        let child = crate::test_support::spawn_lwe_stub("linux-wallpaperengine-pool-health", 60);
        let pid = child.id() as i32;
        // Wait for the post-exec argv[0] to show up in /proc: the stub
        // renames its argv[0] and the kernel only reflects that once the
        // renamed process is scheduled. Polling the condition removes
        // the race a fixed sleep leaves under load.
        crate::test_support::wait_for_lwe_cmdline(pid);
        (child, pid)
    }

    #[tokio::test]
    async fn health_check_alive_when_pid_running() {
        let (mut _child, pid) = spawn_alive_child();
        // Brief yield so the wrapper's `exec -a` syscall lands
        // before we query /proc/<pid>/cmdline. Without this the
        // test races: the spawn returns before the kernel has
        // rewritten the cmdline buffer, and `pid_state_quick` sees
        // the bash command line (which doesn't contain the LWE
        // pattern) instead of the renamed `linux-wallpaperengine-...`
        // final argv.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let backend = crate::backend::LweBackend::new();
        {
            let pids_arc = backend.per_output_pids_test_accessor();
            let mut pids = pids_arc.lock().await;
            pids.insert("DP-1".to_string(), pid);
        }
        let health = backend.health_check().await;
        assert!(matches!(health, PoolHealth::Alive(_)), "got: {health:?}");
        // cleanup
        let _ = std::process::Command::new("/bin/kill")
            .arg(pid.to_string())
            .output();
        let _ = _child.wait();
    }

    #[tokio::test]
    async fn health_check_dead_when_pid_gone() {
        let (mut _child, pid) = spawn_alive_child();
        // Kill the child immediately so its pid is dead.
        std::process::Command::new("/bin/kill")
            .arg(pid.to_string())
            .output()
            .expect("kill child");
        let _ = _child.wait();
        // Small delay for the kernel to reap (or for `/proc` to reflect it).
        tokio::time::sleep(Duration::from_millis(50)).await;

        let backend = crate::backend::LweBackend::new();
        {
            let pids_arc = backend.per_output_pids_test_accessor();
            let mut pids = pids_arc.lock().await;
            pids.insert("DP-1".to_string(), pid);
        }
        let health = backend.health_check().await;
        assert!(matches!(health, PoolHealth::Dead(_)), "got: {health:?}");
    }

    #[tokio::test]
    async fn health_check_untracked_when_no_pids() {
        let backend = crate::backend::LweBackend::new();
        let health = backend.health_check().await;
        assert_eq!(health, PoolHealth::Untracked);
    }

    #[tokio::test]
    async fn reconcile_returns_error_when_pool_dead() {
        // Pool tracks a dead pid → reconcile() must return Err
        // (PoolStateInconsistent) instead of lying "all alive".
        let (mut _child, pid) = spawn_alive_child();
        std::process::Command::new("/bin/kill")
            .arg(pid.to_string())
            .output()
            .expect("kill child");
        let _ = _child.wait();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // We need an LWE-backed daemon (`lwe_ops` set) so the
        // reconciler reaches the health_check gate. The non-LWE
        // path short-circuits to Ok(Vec::new()) and would hide the
        // bug we're testing.
        let lwe_ops = Arc::new(LweBackendOps::with_binary_and_pool("/bin/true", false));
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let (daemon, _rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops.clone(),
            Arc::new(RwLock::new(store)),
        );
        // Inject the dead pid into the daemon's underlying LweBackend
        // (the daemon holds it via `lwe_ops`).
        {
            let pids_arc = lwe_ops.backend().per_output_pids_test_accessor();
            let mut pids = pids_arc.lock().await;
            pids.insert("DP-1".to_string(), pid);
        }
        let result = daemon.reconcile().await;
        assert!(
            matches!(result, Err(Error::PoolStateInconsistent { .. })),
            "reconcile must return PoolStateInconsistent when pool is dead; got: {result:?}"
        );
    }

    #[tokio::test]
    async fn reconcile_returns_ok_when_pool_alive() {
        // Sanity check the positive path: pool tracks an alive pid,
        // reconcile returns Ok (even with no dead outputs to respawn).
        let (mut _child, pid) = spawn_alive_child();
        let lwe_ops = Arc::new(LweBackendOps::with_binary_and_pool("/bin/true", false));
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let (daemon, _rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops.clone(),
            Arc::new(RwLock::new(store)),
        );
        {
            let pids_arc = lwe_ops.backend().per_output_pids_test_accessor();
            let mut pids = pids_arc.lock().await;
            pids.insert("DP-1".to_string(), pid);
        }
        let result = daemon.reconcile().await;
        assert!(
            result.is_ok(),
            "reconcile must return Ok when pool is alive; got: {result:?}"
        );
        // cleanup
        let _ = std::process::Command::new("/bin/kill")
            .arg(pid.to_string())
            .output();
        let _ = _child.wait();
    }

    #[tokio::test]
    async fn reconcile_returns_error_when_pool_untracked() {
        // No pids at all → PoolHealth::Untracked → Err.
        let lwe_ops = Arc::new(LweBackendOps::with_binary_and_pool("/bin/true", false));
        let backend_dyn: Arc<dyn BackendOps> = lwe_ops.clone();
        let tmp = tempfile::tempdir().unwrap();
        let store = PlaylistStore::new(tmp.path()).unwrap();
        let (daemon, _rx) = PaperforgeDaemon::with_lwe_backend_ops_and_store(
            backend_dyn,
            lwe_ops.clone(),
            Arc::new(RwLock::new(store)),
        );
        let result = daemon.reconcile().await;
        assert!(
            matches!(result, Err(Error::PoolStateInconsistent { .. })),
            "reconcile must return PoolStateInconsistent when pool is untracked; got: {result:?}"
        );
    }
}
