//! The governor: one cycle of gather, decide, apply.
//!
//! [`Governor`] wires the three pieces together:
//!
//! 1. [`CompositorSource`](crate::compositor::CompositorSource) —
//!    what is on screen.
//! 2. [`proc_scan`] — which wallpaper processes are alive, and whether
//!    games or heavy compilations are running.
//! 3. [`policy`] — the rules that turn those two facts into a
//!    decision per output.
//!
//! The decision is applied through
//! [`paperforge_core::fps_control::FpsController`], the trait the rest
//! of paperforge uses to pause a wallpaper.
//!
//! The crate is a library: the daemon loop lives in the binary, so
//! the governor can be driven by a test, by the CLI, or by anything
//! else that wants per-output pause decisions.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use paperforge_core::error::Result;
use paperforge_core::fps_control::FpsController;

use crate::compositor::{CompositorSnapshot, CompositorSource};
use crate::controller::{PidResolver, SnapshotPidResolver};
use crate::policy::{composition_states, decide, Evaluation, GovernorPolicy};
use crate::pressure::read_host_load;
use crate::proc_scan::{default_wallpaper_names, scan_with_exclusions, with_wallpaper_name};
use crate::respawn::WallpaperRespawner;

/// A wallpaper the governor knows about.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedWallpaper {
    /// Output the wallpaper renders on.
    output: String,
    /// Whether the wallpaper is currently paused.
    paused: bool,
}

/// Which wallpaper processes are currently paused.
///
/// The governor only signals a transition (paused -> running or
/// running -> paused), never the same state twice.
#[derive(Debug, Default)]
pub struct PauseState {
    tracked: HashMap<i32, TrackedWallpaper>,
}

impl PauseState {
    /// Build an empty state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Is the wallpaper of `pid` paused?
    pub fn is_paused(&self, pid: i32) -> bool {
        self.tracked.get(&pid).map(|w| w.paused).unwrap_or(false)
    }

    /// The output a wallpaper PID belongs to.
    pub fn output_for(&self, pid: i32) -> Option<&str> {
        self.tracked.get(&pid).map(|w| w.output.as_str())
    }

    /// Forget the state of the wallpapers that are gone.
    pub fn retain_live(&mut self, live: &[i32]) {
        self.tracked.retain(|pid, _| live.contains(pid));
    }

    /// The PIDs that are currently paused.
    pub fn paused_pids(&self) -> Vec<i32> {
        let mut pids: Vec<i32> = self
            .tracked
            .iter()
            .filter(|(_, w)| w.paused)
            .map(|(pid, _)| *pid)
            .collect();
        pids.sort_unstable();
        pids
    }
}

/// The per-output governor.
pub struct Governor {
    /// The rules and their thresholds.
    policy: GovernorPolicy,
    /// Where the composition data comes from.
    compositor: Arc<dyn CompositorSource>,
    /// Resolves an output to the PID of its wallpaper process.
    resolver: Arc<SnapshotPidResolver>,
    /// Applies the decisions.
    controller: Arc<dyn FpsController>,
    /// Root of the proc filesystem (`/proc`).
    proc_root: PathBuf,
    /// Root of the sys filesystem (`/sys`).
    sys_root: PathBuf,
    /// Accepted wallpaper binary names.
    wallpaper_names: Vec<String>,
}

impl Governor {
    /// Build a governor.
    ///
    /// `resolver` and `controller` are kept apart on purpose: the
    /// resolver is refreshed by the process scan on every cycle, while
    /// the controller is the object that actually sends the signals.
    /// The production wiring is
    /// `SignalController::new(resolver.clone())`.
    pub fn new(
        policy: GovernorPolicy,
        compositor: Arc<dyn CompositorSource>,
        resolver: Arc<SnapshotPidResolver>,
        controller: Arc<dyn FpsController>,
    ) -> Self {
        Self {
            policy,
            compositor,
            resolver,
            controller,
            proc_root: PathBuf::from("/proc"),
            sys_root: PathBuf::from("/sys"),
            wallpaper_names: default_wallpaper_names(),
        }
    }

    /// Override the proc and sys roots. Used by tests.
    pub fn with_roots(
        mut self,
        proc_root: impl Into<PathBuf>,
        sys_root: impl Into<PathBuf>,
    ) -> Self {
        self.proc_root = proc_root.into();
        self.sys_root = sys_root.into();
        self
    }

    /// Accept an extra wallpaper binary name (e.g. the basename of a
    /// resolved binary that is not called `linux-wallpaperengine`).
    pub fn with_wallpaper_name(mut self, name: impl Into<String>) -> Self {
        self.wallpaper_names = with_wallpaper_name(std::mem::take(&mut self.wallpaper_names), name);
        self
    }

    /// Replace the accepted wallpaper binary names.
    pub fn with_wallpaper_names(mut self, names: Vec<String>) -> Self {
        self.wallpaper_names = names;
        self
    }

    /// The policy in force.
    pub fn policy(&self) -> &GovernorPolicy {
        &self.policy
    }

    /// The accepted wallpaper binary names.
    pub fn wallpaper_names(&self) -> &[String] {
        &self.wallpaper_names
    }

    /// Run one evaluation cycle: gather the facts and apply the rules.
    ///
    /// A compositor that cannot be queried is not fatal: the cycle
    /// continues with an empty composition (nothing is on screen, so
    /// nothing is paused because of it) and the error is reported in
    /// the evaluation payload.
    pub async fn evaluate(&self) -> Result<Evaluation> {
        let (snapshot, compositor_error) = match self.compositor.snapshot().await {
            Ok(snapshot) => (snapshot, None),
            Err(e) => {
                tracing::warn!(
                    target: "paperforge",
                    "governor: compositor snapshot failed ({}): {e}; assuming nothing is on screen",
                    self.compositor.id()
                );
                (CompositorSnapshot::default(), Some(e.to_string()))
            }
        };

        let names: Vec<&str> = self.wallpaper_names.iter().map(String::as_str).collect();
        let proc = scan_with_exclusions(
            &self.proc_root,
            self.policy.pause_on_compile,
            &names,
            &self.policy.excluded_app_ids,
        );
        self.resolver.update(&proc.wallpapers);

        let host = read_host_load(&self.proc_root, &self.sys_root);
        let states = composition_states(&snapshot, self.policy.mode);
        let mut evaluation = decide(
            &self.policy,
            &states,
            &proc.wallpapers,
            &host,
            proc.game_process,
            proc.heavy_compile,
        );
        evaluation.compositor_error = compositor_error;
        Ok(evaluation)
    }

    /// Apply an evaluation: pause and resume the wallpapers so the
    /// running state matches the decision.
    ///
    /// Only transitions are signalled: a wallpaper that is already in
    /// the wanted state is left alone.
    pub async fn apply(&self, state: &mut PauseState, evaluation: &Evaluation) -> Result<()> {
        for decision in &evaluation.decisions {
            let was_paused = state.is_paused(decision.pid);
            if decision.pause && !was_paused {
                self.controller.pause_hard(&decision.output).await?;
                tracing::info!(
                    target: "paperforge",
                    "governor: paused {} (pid={}) reasons={:?} covered={:.1}%",
                    decision.output,
                    decision.pid,
                    decision.reasons,
                    decision.covered_ratio * 100.0
                );
            } else if !decision.pause && was_paused {
                self.controller.resume_hard(&decision.output).await?;
                tracing::info!(
                    target: "paperforge",
                    "governor: resumed {} (pid={})",
                    decision.output,
                    decision.pid
                );
            }
            state.tracked.insert(
                decision.pid,
                TrackedWallpaper {
                    output: decision.output.clone(),
                    paused: decision.pause,
                },
            );
        }
        let live: Vec<i32> = evaluation.decisions.iter().map(|d| d.pid).collect();
        state.retain_live(&live);
        Ok(())
    }

    /// Resume every paused wallpaper.
    ///
    /// Used on shutdown: leaving a wallpaper stopped would freeze it
    /// for the rest of the session.
    pub async fn resume_all(&self, state: &PauseState) {
        for pid in state.paused_pids() {
            let Some(output) = state.output_for(pid).map(str::to_string) else {
                continue;
            };
            if let Err(e) = self.controller.resume_hard(&output).await {
                tracing::warn!(
                    target: "paperforge",
                    "governor: could not resume {output} on shutdown: {e}"
                );
            }
        }
    }

    /// Apply the "release" level: under extreme load, terminate the
    /// wallpaper of the monitors nobody is looking at so the VRAM is
    /// really freed, and bring them back when the load goes away.
    ///
    /// The level is opt-in and disabled unless `release_on_extreme` is
    /// set. The respawner is optional — without one, a released
    /// wallpaper cannot be brought back and the level stays inert.
    pub async fn apply_release(
        &self,
        released: &mut BTreeSet<String>,
        evaluation: &Evaluation,
        respawner: Option<&dyn WallpaperRespawner>,
    ) -> Result<()> {
        if !self.policy.release_on_extreme {
            return Ok(());
        }
        if evaluation.extreme {
            for decision in &evaluation.decisions {
                if released.contains(&decision.output) || decision.covered_ratio < 0.9 {
                    continue;
                }
                let Some(pid) = self.resolver.pid_for_output(&decision.output) else {
                    continue;
                };
                // The wallpaper is terminated, not stopped: a stopped
                // process keeps its textures and frees nothing.
                if let Err(e) = kill(Pid::from_raw(pid), Signal::SIGTERM) {
                    tracing::warn!(
                        target: "paperforge",
                        "governor: could not release {} (pid={pid}): {e}",
                        decision.output
                    );
                    continue;
                }
                released.insert(decision.output.clone());
                tracing::info!(
                    target: "paperforge",
                    "governor: released {} (pid={pid}) to free VRAM",
                    decision.output
                );
            }
        } else if !released.is_empty() {
            for output in released.iter() {
                match respawner {
                    Some(respawner) => {
                        if let Err(e) = respawner.respawn(output).await {
                            tracing::warn!(
                                target: "paperforge",
                                "governor: could not bring {output} back: {e}"
                            );
                        }
                    }
                    None => tracing::warn!(
                        target: "paperforge",
                        "governor: {output} was released and no respawner is configured; \
                         set {rotate} to point at the wallpaper rotation script",
                        rotate = crate::respawn::ROTATE_SCRIPT_ENV
                    ),
                }
            }
            released.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{OutputDecision, Reason};
    use paperforge_core::error::Error;
    use paperforge_core::fps_control::{FakeFpsController, FpsCall};

    struct StaticCompositor {
        snapshot: CompositorSnapshot,
    }

    #[async_trait::async_trait]
    impl CompositorSource for StaticCompositor {
        fn id(&self) -> &'static str {
            "static"
        }
        async fn snapshot(&self) -> Result<CompositorSnapshot> {
            Ok(self.snapshot.clone())
        }
    }

    fn decision(pid: i32, output: &str, pause: bool) -> OutputDecision {
        OutputDecision {
            output: output.to_string(),
            pid,
            covered_ratio: 1.0,
            focused: false,
            pause,
            reasons: if pause {
                vec![Reason::FullscreenCover]
            } else {
                vec![]
            },
        }
    }

    fn evaluation(decisions: Vec<OutputDecision>) -> Evaluation {
        Evaluation {
            decisions,
            game_process: false,
            heavy_compile: false,
            psi_io: 0.0,
            psi_cpu: 0.0,
            psi_io_full: 0.0,
            vram_pct: 0.0,
            gpu_busy: 0.0,
            extreme: false,
            compositor_error: None,
        }
    }

    fn governor(fake: Arc<FakeFpsController>) -> Governor {
        Governor::new(
            GovernorPolicy::default(),
            Arc::new(StaticCompositor {
                snapshot: CompositorSnapshot::default(),
            }),
            Arc::new(SnapshotPidResolver::new()),
            fake,
        )
    }

    /// Only transitions are signalled: a wallpaper that is already in
    /// the wanted state is not signalled again.
    #[tokio::test]
    async fn apply_signals_only_transitions() {
        let fake = Arc::new(FakeFpsController::new());
        let governor = governor(fake.clone());
        let mut state = PauseState::new();

        governor
            .apply(&mut state, &evaluation(vec![decision(10, "DP-1", true)]))
            .await
            .expect("apply pause");
        assert_eq!(
            fake.calls_snapshot(),
            vec![FpsCall::PauseHard("DP-1".into())]
        );
        assert!(state.is_paused(10));

        // Same decision again: nothing to do.
        governor
            .apply(&mut state, &evaluation(vec![decision(10, "DP-1", true)]))
            .await
            .expect("apply again");
        assert_eq!(fake.calls_snapshot().len(), 1);

        // The wallpaper must run again.
        governor
            .apply(&mut state, &evaluation(vec![decision(10, "DP-1", false)]))
            .await
            .expect("apply resume");
        assert_eq!(
            fake.calls_snapshot(),
            vec![
                FpsCall::PauseHard("DP-1".into()),
                FpsCall::ResumeHard("DP-1".into())
            ]
        );
        assert!(!state.is_paused(10));
    }

    /// The pause state forgets the wallpapers that are gone.
    #[test]
    fn pause_state_forgets_dead_wallpapers() {
        let mut state = PauseState::new();
        state.tracked.insert(
            10,
            TrackedWallpaper {
                output: "DP-1".to_string(),
                paused: true,
            },
        );
        state.tracked.insert(
            11,
            TrackedWallpaper {
                output: "eDP-1".to_string(),
                paused: false,
            },
        );
        state.retain_live(&[11]);
        assert!(!state.is_paused(10));
        assert!(!state.is_paused(11));
        assert_eq!(state.paused_pids(), Vec::<i32>::new());
    }

    /// A compositor that fails must not stop the governor: the cycle
    /// continues and the error is reported in the payload.
    #[tokio::test]
    async fn a_failing_compositor_is_reported_not_fatal() {
        struct BrokenCompositor;

        #[async_trait::async_trait]
        impl CompositorSource for BrokenCompositor {
            fn id(&self) -> &'static str {
                "broken"
            }
            async fn snapshot(&self) -> Result<CompositorSnapshot> {
                Err(Error::Other(anyhow::anyhow!("compositor is down")))
            }
        }

        let governor = Governor::new(
            GovernorPolicy::default(),
            Arc::new(BrokenCompositor),
            Arc::new(SnapshotPidResolver::new()),
            Arc::new(FakeFpsController::new()),
        );
        let evaluation = governor.evaluate().await.expect("evaluate");
        assert!(evaluation.compositor_error.is_some());
        // Without composition data nothing is on screen, so nothing is
        // paused because of the composition.
        assert!(evaluation
            .decisions
            .iter()
            .all(|d| !d.reasons.contains(&Reason::FullscreenCover)));
    }
}
