//! Bringing a wallpaper back after the "release" level killed it.
//!
//! The release level is the most aggressive move the governor can
//! make: it terminates the wallpaper process of the monitors nobody
//! is looking at, because a paused wallpaper still holds its
//! textures. On the reference host a single wallpaper occupies about
//! 375 MiB of VRAM/GTT while the integrated GPU carveout is 512 MiB,
//! so three wallpapers put the VRAM at 95 % — which is what makes the
//! desktop shell fall over.
//!
//! # Why it is opt-in
//!
//! Between the kill and the respawn the wallpaper override may point
//! at a dead PID, and a desktop plugin that watches the override can
//! then restore **every** wallpaper at once. The level is therefore
//! off by default and only enabled with an explicit opt-in.
//!
//! # No hardcoded paths
//!
//! The playlist directory comes from
//! [`paperforge_core::config::ConfigPaths`] and the rotation script is
//! configured by the operator
//! (`PAPERFORGE_GOV_ROTATE_SCRIPT`). When no script is configured the
//! release level reports that it cannot bring a wallpaper back and
//! leaves the decision to the operator.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use paperforge_core::error::{Error, Result};
use paperforge_core::playlist::PlaylistStore;

/// Environment variable holding the path of the wallpaper rotation
/// script used to bring a released wallpaper back.
pub const ROTATE_SCRIPT_ENV: &str = "PAPERFORGE_GOV_ROTATE_SCRIPT";

/// Brings the wallpaper of an output back after it was released.
#[async_trait::async_trait]
pub trait WallpaperRespawner: Send + Sync {
    /// Bring the wallpaper of `output` back. The implementation must
    /// be idempotent: it may be called twice for the same output.
    async fn respawn(&self, output: &str) -> Result<()>;
}

/// Respawns a wallpaper by handing the playlist that serves it to the
/// configured rotation script.
pub struct RotateScriptRespawner {
    /// The rotation script to run.
    script: PathBuf,
    /// Store used to find the playlist that serves an output.
    playlists: PlaylistStore,
}

impl RotateScriptRespawner {
    /// Build a respawner from an explicit script path and playlist
    /// directory.
    pub fn new(script: impl Into<PathBuf>, playlists_dir: impl Into<PathBuf>) -> Result<Self> {
        let script = script.into();
        let playlists = PlaylistStore::new(playlists_dir)?;
        Ok(Self { script, playlists })
    }

    /// Build a respawner from the environment.
    ///
    /// Returns `None` when [`ROTATE_SCRIPT_ENV`] is unset — there is
    /// then no way to bring a wallpaper back, so the release level
    /// must stay disabled.
    pub fn from_env(playlists_dir: impl Into<PathBuf>) -> Option<Self> {
        let script = std::env::var_os(ROTATE_SCRIPT_ENV)?;
        if script.is_empty() {
            return None;
        }
        Self::new(script, playlists_dir).ok()
    }

    /// The playlist that serves `output`, if any.
    pub fn playlist_for_output(&self, output: &str) -> Option<String> {
        playlist_for_output(&self.playlists, output)
    }
}

/// Find the playlist that targets `output`.
///
/// The playlists are the ones paperforge already manages, read
/// through [`PlaylistStore`].
pub fn playlist_for_output(store: &PlaylistStore, output: &str) -> Option<String> {
    let names = store.list().ok()?;
    for name in names {
        let Ok(playlist) = store.load(&name) else {
            continue;
        };
        if playlist.outputs.iter().any(|o| o == output) {
            return Some(playlist.name);
        }
    }
    None
}

#[async_trait::async_trait]
impl WallpaperRespawner for RotateScriptRespawner {
    async fn respawn(&self, output: &str) -> Result<()> {
        let Some(playlist) = self.playlist_for_output(output) else {
            return Err(Error::Other(anyhow::anyhow!(
                "no playlist targets output {output:?}; cannot respawn its wallpaper"
            )));
        };
        let unit = format!("lwe-respawn-{}-{}", sanitize_unit(&playlist), epoch_secs());
        // The rotation script is run in its own scope so it survives
        // the governor exiting, and so it is not a child of it.
        let spawned = std::process::Command::new("systemd-run")
            .args(["--user", "--scope", "--unit", &unit])
            .env("LWE_SPAWN_STAGGER_S", "0")
            .env("LWE_GLOBAL_SPAWN_COOLDOWN_S", "0")
            .arg(&self.script)
            .arg(&playlist)
            .arg("--apply-now")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(_) => Ok(()),
            Err(e) => Err(Error::Other(anyhow::anyhow!(
                "failed to spawn `{}` for output {output:?}: {e}",
                self.script.display()
            ))),
        }
    }
}

/// Keep a playlist name usable as a systemd unit name fragment.
fn sanitize_unit(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Seconds since the Unix epoch.
fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Default playlist directory for the current user.
///
/// Reads it from [`paperforge_core::config::ConfigPaths`] so the
/// location follows XDG instead of being hardcoded.
pub fn default_playlists_dir() -> Option<PathBuf> {
    let paths = paperforge_core::config::ConfigPaths::defaults().ok()?;
    Some(paths.playlists_dir)
}

/// Resolve the rotation script from the environment, if set.
pub fn rotate_script_from_env() -> Option<PathBuf> {
    let raw = std::env::var_os(ROTATE_SCRIPT_ENV)?;
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperforge_core::playlist::Playlist;
    use std::path::Path;

    fn store_with(dir: &Path, playlists: &[Playlist]) -> PlaylistStore {
        let store = PlaylistStore::new(dir).expect("store");
        for playlist in playlists {
            store.save(playlist).expect("save");
        }
        store
    }

    /// The playlist that targets an output is found by name.
    #[test]
    fn playlist_for_output_is_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_with(
            dir.path(),
            &[
                Playlist {
                    name: "night".to_string(),
                    description: None,
                    outputs: vec!["DP-1".to_string()],
                    wallpapers: vec![],
                    fill: paperforge_core::playlist::FillMode::Fill,
                    monitor_orientation: paperforge_core::playlist::MonitorOrientation::Landscape,
                    orientation_fallback: paperforge_core::playlist::OrientationFallback::Allow,
                },
                Playlist {
                    name: "other".to_string(),
                    description: None,
                    outputs: vec!["eDP-1".to_string()],
                    wallpapers: vec![],
                    fill: paperforge_core::playlist::FillMode::Fill,
                    monitor_orientation: paperforge_core::playlist::MonitorOrientation::Landscape,
                    orientation_fallback: paperforge_core::playlist::OrientationFallback::Allow,
                },
            ],
        );
        assert_eq!(
            playlist_for_output(&store, "DP-1"),
            Some("night".to_string())
        );
        assert_eq!(
            playlist_for_output(&store, "eDP-1"),
            Some("other".to_string())
        );
        assert_eq!(playlist_for_output(&store, "HDMI-A-1"), None);
    }

    /// A playlist name that is not unit-safe is sanitised before it
    /// becomes part of a systemd unit name.
    #[test]
    fn unit_names_are_sanitised() {
        assert_eq!(sanitize_unit("my playlist/2"), "my-playlist-2");
    }
}
