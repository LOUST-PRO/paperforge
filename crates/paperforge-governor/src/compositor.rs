//! The compositor seam.
//!
//! The governor needs to know, per output, how much of the screen is
//! covered by windows and whether a game is running on that output.
//! Every compositor exposes that data differently, so the governor
//! must not know any compositor's IPC format.
//!
//! [`CompositorSource`] is that seam: a compositor implementation
//! returns *normalised geometry* — the list of outputs and the list of
//! windows, with each window already resolved to the output it lives
//! on. Everything else (coverage ratios, fullscreen detection, game
//! detection) lives in [`crate::policy`] and is compositor-agnostic.
//!
//! # Why the window is resolved to an output
//!
//! niri models "window → workspace → output", Hyprland models
//! "window → workspace → monitor", Sway models "window → output"
//! directly. The seam normalises all three into "window → output" so
//! the rule table only ever deals with outputs.
//!
//! # Supported compositors
//!
//! | Compositor | Status |
//! |---|---|
//! | niri | implemented ([`NiriCompositor`]) |
//! | Hyprland | **not implemented** — see the README for the data an implementation must supply |
//! | Sway | **not implemented** — same |
//!
//! Adding a compositor means implementing [`CompositorSource`] and
//! nothing else: the rule table, the process scan and the pause
//! plumbing are shared.

use std::collections::BTreeMap;

use paperforge_core::error::{Error, Result};

/// Logical geometry of one output.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputGeometry {
    /// Compositor-assigned output name (e.g. `"DP-1"`, `"eDP-1"`).
    pub name: String,
    /// Logical width in output-local pixels.
    pub width: f64,
    /// Logical height in output-local pixels.
    pub height: f64,
}

/// One window, normalised across compositors.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WindowGeometry {
    /// Output the window is visible on. `None` when the window is not
    /// bound to any output (popped out, on a hidden workspace, ...).
    pub output: Option<String>,
    /// Application id (e.g. `"steam_app_1623730"`, `"foot"`).
    pub app_id: Option<String>,
    /// Window title.
    pub title: Option<String>,
    /// Whether the window currently has keyboard focus.
    pub focused: bool,
    /// Size of the window in output-local pixels. `None` when the
    /// compositor did not report one (e.g. an unmapped window).
    pub tile_size: Option<(f64, f64)>,
}

/// A snapshot of the composition state of the session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompositorSnapshot {
    /// Outputs known to the compositor.
    pub outputs: Vec<OutputGeometry>,
    /// Visible windows, each resolved to its output.
    pub windows: Vec<WindowGeometry>,
}

/// Source of composition data.
///
/// The governor depends on this trait, never on a concrete compositor.
/// Implementations must be cheap enough to call on every poll: the
/// niri implementation issues three `niri msg --json` invocations,
/// which cost roughly 14 ms each on a modern host.
#[async_trait::async_trait]
pub trait CompositorSource: Send + Sync {
    /// Stable identifier of the backend, used in logs and in the
    /// decision payload (e.g. `"niri"`).
    fn id(&self) -> &'static str;

    /// Snapshot of outputs and visible windows.
    async fn snapshot(&self) -> Result<CompositorSnapshot>;
}

/// niri implementation of [`CompositorSource`].
///
/// Uses `niri msg --json outputs|workspaces|windows`. Only windows on
/// the **active** workspace of their output are reported: a window on
/// a hidden workspace is not on screen and must not count as
/// coverage.
pub struct NiriCompositor {
    /// The CLI binary to invoke. Overridable for tests.
    command: String,
}

impl NiriCompositor {
    /// Build a source that shells out to `niri`.
    pub fn new() -> Self {
        Self {
            command: "niri".to_string(),
        }
    }

    /// Build a source that shells out to a different binary (tests).
    pub fn with_command(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
        }
    }
}

impl Default for NiriCompositor {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl CompositorSource for NiriCompositor {
    fn id(&self) -> &'static str {
        "niri"
    }

    async fn snapshot(&self) -> Result<CompositorSnapshot> {
        let (outputs_raw, workspaces_raw, windows_raw) = tokio::join!(
            self.run("outputs"),
            self.run("workspaces"),
            self.run("windows")
        );
        let outputs_raw = outputs_raw?;
        let workspaces_raw = workspaces_raw?;
        let windows_raw = windows_raw?;
        parse_snapshot(&outputs_raw, &workspaces_raw, &windows_raw)
    }
}

impl NiriCompositor {
    /// Run `niri msg --json <what>` and return stdout.
    async fn run(&self, what: &str) -> Result<String> {
        let out = tokio::process::Command::new(&self.command)
            .arg("msg")
            .arg("--json")
            .arg(what)
            .output()
            .await
            .map_err(|e| {
                Error::BackendFailure {
                    kind: "compositor-ipc".to_string(),
                    message: format!("failed to spawn `{} msg --json {what}`: {e}", self.command),
                }
            })?;
        if !out.status.success() {
            return Err(Error::BackendFailure {
                kind: "compositor-ipc".to_string(),
                message: format!(
                    "`{} msg --json {what}` exited {}: {}",
                    self.command,
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// Parse the three niri payloads into a normalised snapshot.
///
/// Split out from the IPC calls so it can be exercised against
/// fixtures without a running compositor.
pub fn parse_snapshot(
    outputs_raw: &str,
    workspaces_raw: &str,
    windows_raw: &str,
) -> Result<CompositorSnapshot> {
    let outputs = parse_outputs(outputs_raw)?;
    let workspaces = parse_workspaces(workspaces_raw)?;
    let windows = parse_windows(windows_raw, &workspaces)?;
    Ok(CompositorSnapshot { outputs, windows })
}

/// Parse `niri msg --json outputs`.
///
/// niri returns an **object** keyed by output name, not an array.
/// The key is the canonical name; the `name` field inside the value
/// is used as a fallback when the key is missing.
fn parse_outputs(raw: &str) -> Result<Vec<OutputGeometry>> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| Error::BackendFailure {
            kind: "compositor-ipc".to_string(),
            message: format!("outputs JSON parse: {e}"),
        })?;
    let object = value.as_object().ok_or_else(|| Error::BackendFailure {
        kind: "compositor-ipc".to_string(),
        message: "outputs JSON is not an object".to_string(),
    })?;
    let mut outputs = Vec::with_capacity(object.len());
    for (key, info) in object {
        let logical = info.get("logical");
        let width = logical
            .and_then(|l| l.get("width"))
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let height = logical
            .and_then(|l| l.get("height"))
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let name = info
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(key.as_str())
            .to_string();
        outputs.push(OutputGeometry {
            name,
            width,
            height,
        });
    }
    outputs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(outputs)
}

/// Parse `niri msg --json workspaces` into `id -> (output, is_active)`.
fn parse_workspaces(raw: &str) -> Result<BTreeMap<u64, (Option<String>, bool)>> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| Error::BackendFailure {
            kind: "compositor-ipc".to_string(),
            message: format!("workspaces JSON parse: {e}"),
        })?;
    let array = value.as_array().ok_or_else(|| Error::BackendFailure {
        kind: "compositor-ipc".to_string(),
        message: "workspaces JSON is not an array".to_string(),
    })?;
    let mut workspaces = BTreeMap::new();
    for ws in array {
        let Some(id) = ws.get("id").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let output = ws
            .get("output")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let is_active = ws
            .get("is_active")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        workspaces.insert(id, (output, is_active));
    }
    Ok(workspaces)
}

/// Parse `niri msg --json windows`, resolving each window to its
/// output through the workspace map.
///
/// Windows on inactive workspaces are dropped: they are not on screen.
fn parse_windows(
    raw: &str,
    workspaces: &BTreeMap<u64, (Option<String>, bool)>,
) -> Result<Vec<WindowGeometry>> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| Error::BackendFailure {
            kind: "compositor-ipc".to_string(),
            message: format!("windows JSON parse: {e}"),
        })?;
    let array = value.as_array().ok_or_else(|| Error::BackendFailure {
        kind: "compositor-ipc".to_string(),
        message: "windows JSON is not an array".to_string(),
    })?;
    let mut windows = Vec::with_capacity(array.len());
    for w in array {
        let workspace_id = w.get("workspace_id").and_then(serde_json::Value::as_u64);
        // Resolve window -> output through the workspace. A window on
        // a workspace that is not the active one on its output is not
        // on screen: it is dropped, so it can never count as
        // coverage.
        let output = match workspace_id.and_then(|id| workspaces.get(&id)) {
            Some((output, true)) => output.clone(),
            Some((_, false)) => continue,
            None => None,
        };
        let app_id = w
            .get("app_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let title = w
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let focused = w
            .get("is_focused")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let layout = w.get("layout");
        let tile_size = layout
            .and_then(|l| l.get("tile_size"))
            .or_else(|| layout.and_then(|l| l.get("window_size")))
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                let w = a.first().and_then(serde_json::Value::as_f64).unwrap_or(0.0);
                let h = a.get(1).and_then(serde_json::Value::as_f64).unwrap_or(0.0);
                (w, h)
            });
        windows.push(WindowGeometry {
            output,
            app_id,
            title,
            focused,
            tile_size,
        });
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUTS: &str = r#"{
        "eDP-1": {"name": "eDP-1", "logical": {"width": 1920.0, "height": 1080.0, "transform": "Normal"}},
        "DP-1": {"name": "DP-1", "logical": {"width": 2560.0, "height": 1440.0, "transform": "Normal"}}
    }"#;

    const WORKSPACES: &str = r#"[
        {"id": 63, "output": "eDP-1", "is_active": true},
        {"id": 67, "output": "DP-1", "is_active": true},
        {"id": 70, "output": "DP-1", "is_active": false}
    ]"#;

    const WINDOWS: &str = r#"[
        {"id": 206, "title": "Pal", "app_id": "steam_app_1623730", "workspace_id": 63, "is_focused": false, "layout": {"tile_size": [1920.0, 1080.0], "window_size": [1920.0, 1080.0]}},
        {"id": 191, "title": "Discord", "app_id": "discord", "workspace_id": 67, "is_focused": true, "layout": {"tile_size": [1280.0, 720.0], "window_size": [1280.0, 720.0]}},
        {"id": 300, "title": "Hidden", "app_id": "foot", "workspace_id": 70, "is_focused": false, "layout": {"tile_size": [2560.0, 1440.0], "window_size": [2560.0, 1440.0]}}
    ]"#;

    /// Outputs are parsed from an object keyed by name and sorted by
    /// name so the decision payload is deterministic.
    #[test]
    fn outputs_are_parsed_and_sorted() {
        let snap = parse_snapshot(OUTPUTS, WORKSPACES, WINDOWS).unwrap();
        assert_eq!(snap.outputs.len(), 2);
        assert_eq!(snap.outputs[0].name, "DP-1");
        assert_eq!(snap.outputs[0].width, 2560.0);
        assert_eq!(snap.outputs[1].name, "eDP-1");
        assert_eq!(snap.outputs[1].height, 1080.0);
    }

    /// A window on an inactive workspace is not on screen: it must not
    /// be reported, otherwise it would count as full coverage.
    #[test]
    fn windows_on_inactive_workspaces_are_dropped() {
        let snap = parse_snapshot(OUTPUTS, WORKSPACES, WINDOWS).unwrap();
        assert_eq!(snap.windows.len(), 2);
        assert!(snap
            .windows
            .iter()
            .all(|w| w.title.as_deref() != Some("Hidden")));
    }

    /// Each visible window carries the output it lives on.
    #[test]
    fn windows_resolve_to_their_output() {
        let snap = parse_snapshot(OUTPUTS, WORKSPACES, WINDOWS).unwrap();
        let pal = snap
            .windows
            .iter()
            .find(|w| w.title.as_deref() == Some("Pal"))
            .unwrap();
        assert_eq!(pal.output.as_deref(), Some("eDP-1"));
        assert_eq!(pal.tile_size, Some((1920.0, 1080.0)));
        assert!(!pal.focused);

        let discord = snap
            .windows
            .iter()
            .find(|w| w.title.as_deref() == Some("Discord"))
            .unwrap();
        assert_eq!(discord.output.as_deref(), Some("DP-1"));
        assert!(discord.focused);
    }

    /// When a compositor reports no tile size, `window_size` is used
    /// as the fallback so the window still contributes coverage.
    #[test]
    fn window_size_is_used_when_tile_size_is_missing() {
        let raw = r#"[{"id": 1, "title": "t", "app_id": "a", "workspace_id": 63, "is_focused": false, "layout": {"window_size": [800.0, 600.0]}}]"#;
        let snap = parse_snapshot(OUTPUTS, WORKSPACES, raw).unwrap();
        assert_eq!(snap.windows[0].tile_size, Some((800.0, 600.0)));
    }

    /// Malformed payloads must produce an error, not a panic.
    #[test]
    fn malformed_payloads_are_rejected() {
        assert!(parse_snapshot("[]", WORKSPACES, WINDOWS).is_err());
        assert!(parse_snapshot(OUTPUTS, "{}", WINDOWS).is_err());
        assert!(parse_snapshot(OUTPUTS, WORKSPACES, "{}").is_err());
    }

    /// Empty compositor output is valid and means "nothing on screen".
    #[test]
    fn empty_payloads_are_valid() {
        let snap = parse_snapshot("{}", "[]", "[]").unwrap();
        assert!(snap.outputs.is_empty());
        assert!(snap.windows.is_empty());
    }
}
