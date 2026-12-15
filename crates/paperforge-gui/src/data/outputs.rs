//! Outputs panel — local scan via `CompositorHotplugSource`.
//!
//! The GUI consumes the same `CompositorHotplugSource` as the TUI
//! (`swaymsg -t get_outputs` / `hyprctl monitors -j` via the binary
//! the operator has installed). The full hotplug watcher (with diff
//! detection) lives in `paperforge-core::hotplug`; for PR 3 we just
//! fetch the current snapshot every 2s.
//!
//! Why no full watcher here: the watcher owns a `tokio::spawn` task
//! that lives for the GUI's lifetime and requires `use_coroutine`
//! wiring in `app.rs`. PR 3 keeps the data layer stateless; the loop
//! that calls `refresh_outputs` lives in `ui::root`. PR 4 adds the
//! watcher once we have a single "scan everything once at startup"
//! cadence.

use std::sync::Arc;

use paperforge_core::hotplug::{CompositorHotplugSource, HotplugSource, Output};

use crate::error::GuiError;

/// Fetch the current set of Wayland outputs from the compositor.
///
/// Returns `(outputs, error)`:
/// - On success: `(Vec<Output>, None)`.
/// - On failure: `(Vec::new(), Some(GuiError))` — the caller keeps
///   the previous snapshot (keep-stale-data UX policy) and surfaces
///   the error via the status banner.
///
/// The `CompositorHotplugSource::list_outputs` call is async-friendly
/// (it spawns a subprocess internally and returns a future), so we
/// do NOT wrap it in `spawn_blocking` — the call is short and
/// doesn't touch the local filesystem.
#[allow(dead_code)] // consumed by ui/root.rs in PR 3 coroutine
pub async fn refresh_outputs(src: Arc<CompositorHotplugSource>) -> (Vec<Output>, Option<GuiError>) {
    match src.list_outputs().await {
        Ok(v) => (v, None),
        Err(e) => (Vec::new(), Some(GuiError::Core(format!("[outputs] {e}")))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refresh_outputs_unavailable_source_returns_empty_no_error() {
        // A source with no compositor CLI configured — the "nothing
        // configured" state. The trait impl returns `Ok(Vec::new())`
        // for it: a "nothing configured" situation, NOT an error.
        //
        // The source is built explicitly instead of with `detect()`:
        // `detect()` binds whatever CLI the host's PATH offers, so on
        // a machine that HAS a compositor CLI this test would run the
        // real one — and a compositor that is installed but not
        // reachable (no `NIRI_SOCKET` outside the compositor's own
        // session) exits non-zero, which used to fail this test on the
        // development machine while CI stayed green.
        let src = Arc::new(CompositorHotplugSource::without_cmd());
        let (v, err) = refresh_outputs(src).await;
        assert!(
            err.is_none(),
            "missing compositor CLI must not error: {err:?}"
        );
        assert!(
            v.is_empty(),
            "a source with no CLI must report no outputs, got {v:?}"
        );
    }
}
