//! The pause seam: turning a decision into a signal.
//!
//! The governor does not send signals itself. It goes through
//! [`paperforge_core::fps_control::FpsController`], the trait the
//! rest of paperforge already uses for exactly this — `pause_hard`
//! is `SIGSTOP`, `resume_hard` is `SIGCONT`. Reusing the house trait
//! means the governor can be driven by the recording fake
//! ([`paperforge_core::fps_control::FakeFpsController`]) in tests and
//! by a real signal sender in production, with no API of its own.
//!
//! # PID resolution
//!
//! `FpsController` is addressed by **output name**, but a signal needs
//! a PID. The mapping comes from [`PidResolver`]; the production
//! implementation ([`SnapshotPidResolver`]) is fed by the process scan
//! on every cycle, so it always reflects the wallpaper processes that
//! are alive *right now*.
//!
//! # Safety
//!
//! Only wallpaper processes are ever signalled, and only those the
//! scan identified by `argv[0]`. A wallpaper process without a
//! `--screen-root` argument has no output and is therefore never
//! resolved, never signalled.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use paperforge_core::error::{Error, Result};
use paperforge_core::fps_control::FpsController;

use crate::proc_scan::WallpaperProc;

/// Resolves an output name to the PID of its wallpaper process.
pub trait PidResolver: Send + Sync {
    /// PID of the wallpaper process for `output`, if any.
    fn pid_for_output(&self, output: &str) -> Option<i32>;
}

/// A [`PidResolver`] backed by the latest process scan.
///
/// The map is refreshed on every poll, so a wallpaper process that
/// died is dropped and a new one is picked up.
#[derive(Debug, Default)]
pub struct SnapshotPidResolver {
    pids: Mutex<HashMap<String, i32>>,
}

impl SnapshotPidResolver {
    /// Build an empty resolver.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the map with the outputs of a fresh scan.
    pub fn update(&self, wallpapers: &[WallpaperProc]) {
        let mut guard = self.pids.lock().expect("pid resolver poisoned");
        *guard = crate::proc_scan::pid_map(wallpapers);
    }
}

impl PidResolver for SnapshotPidResolver {
    fn pid_for_output(&self, output: &str) -> Option<i32> {
        let guard = self.pids.lock().expect("pid resolver poisoned");
        guard.get(output).copied()
    }
}

/// Sends `SIGSTOP` / `SIGCONT` to the wallpaper process of an output.
///
/// Implements [`FpsController`]; only the two hard-pause methods are
/// meaningful here. The FPS-tier methods are inherited from the trait
/// for compatibility and report a structured error instead of
/// pretending to work.
pub struct SignalController {
    resolver: Arc<dyn PidResolver>,
}

impl SignalController {
    /// Build a controller that resolves PIDs through `resolver`.
    pub fn new(resolver: Arc<dyn PidResolver>) -> Self {
        Self { resolver }
    }

    fn signal(&self, output: &str, signal: Signal) -> Result<()> {
        let pid = self.resolver.pid_for_output(output).ok_or_else(|| {
            Error::Other(anyhow::anyhow!(
                "no live wallpaper process for output {output:?}"
            ))
        })?;
        if pid <= 0 {
            return Err(Error::Other(anyhow::anyhow!(
                "refusing to signal pid {pid} for output {output:?}"
            )));
        }
        kill(Pid::from_raw(pid), signal)
            .map_err(|e| Error::Other(anyhow::anyhow!("kill({pid}, {signal:?}): {e}")))
    }
}

#[async_trait::async_trait]
impl FpsController for SignalController {
    /// Not used by this governor: the wallpaper engine has no
    /// FPS-cycle handler.
    async fn cycle_down(&self, output: &str) -> Result<()> {
        Err(Error::Other(anyhow::anyhow!(
            "cycle_down({output:?}) is not supported by the wallpaper governor"
        )))
    }

    /// `SIGSTOP` the wallpaper process of `output`.
    async fn pause_hard(&self, output: &str) -> Result<()> {
        self.signal(output, Signal::SIGSTOP)
    }

    /// `SIGCONT` the wallpaper process of `output`.
    async fn resume_hard(&self, output: &str) -> Result<()> {
        self.signal(output, Signal::SIGCONT)
    }

    /// Not used by this governor: the duty-cycle pause is a daemon
    /// feature, not a governor one.
    async fn pause_frame(&self, output: &str) -> Result<()> {
        Err(Error::Other(anyhow::anyhow!(
            "pause_frame({output:?}) is not supported by the wallpaper governor"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperforge_core::fps_control::FpsCall;

    #[derive(Default)]
    struct StaticResolver {
        pids: HashMap<String, i32>,
    }

    impl PidResolver for StaticResolver {
        fn pid_for_output(&self, output: &str) -> Option<i32> {
            self.pids.get(output).copied()
        }
    }

    /// The resolver is fed by the scan and maps output -> pid.
    #[tokio::test]
    async fn resolver_is_fed_by_the_scan() {
        let resolver = SnapshotPidResolver::new();
        resolver.update(&[
            WallpaperProc {
                pid: 10,
                output: "DP-1".to_string(),
            },
            WallpaperProc {
                pid: 11,
                output: "eDP-1".to_string(),
            },
        ]);
        assert_eq!(resolver.pid_for_output("DP-1"), Some(10));
        assert_eq!(resolver.pid_for_output("eDP-1"), Some(11));
        assert_eq!(resolver.pid_for_output("HDMI-A-1"), None);
    }

    /// An unknown output yields a structured error, not a panic and
    /// not a signal to pid 0 (which would hit the whole process
    /// group).
    #[tokio::test]
    async fn unknown_output_is_an_error() {
        let resolver: Arc<dyn PidResolver> = Arc::new(StaticResolver::default());
        let controller = SignalController::new(resolver);
        assert!(controller.pause_hard("DP-1").await.is_err());
        assert!(controller.resume_hard("DP-1").await.is_err());
    }

    /// The trait surface is exercised through `dyn FpsController`, the
    /// way the daemon uses it.
    #[tokio::test]
    async fn trait_surface_is_reachable() {
        let resolver: Arc<dyn PidResolver> = Arc::new(StaticResolver::default());
        let controller: Arc<dyn FpsController> = Arc::new(SignalController::new(resolver));
        assert!(controller.cycle_down("DP-1").await.is_err());
        assert!(controller.pause_frame("DP-1").await.is_err());
        // The recording fake from paperforge-core is the contract the
        // governor is written against.
        let fake = paperforge_core::fps_control::FakeFpsController::new();
        fake.pause_hard("DP-1").await.unwrap();
        assert_eq!(
            fake.calls_snapshot(),
            vec![FpsCall::PauseHard("DP-1".into())]
        );
    }
}
