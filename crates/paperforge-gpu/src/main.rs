//! paperforge-gpu — GPUI Niri spike
//!
//! Validates that GPUI 0.3.0 + gpui-component 1.0.0 compile + boot a window
//! on Niri (Wayland compositor). Adapted from the upstream
//! `examples/hello_world` in GPUI 0.3.0.
//!
//! Run with: `cargo run -p paperforge-gpu` (requires a Wayland session).
//!
//! Outcome: if this prints "Hello, World!" + a button
//! in a Niri window, the GPUI stack works end-to-end and we can proceed to
//! the migration PRs (Sheet / Sidebar / DataTable / DockArea /
//! TrayIcon). If it crashes or fails to open a window, the spike blocked and
//! we re-evaluate.
//!
//! API note (2026-12-14): GPUI 0.3.0 moved the platform implementation out of
//! the `gpui` crate. `Application::new()` is gone; the app is now built from
//! a `Platform` via `Application::with_platform(...)`, and the published
//! `gpui_platform` crate selects the backend for the current target (Wayland
//! / X11 on Linux). `gpui_platform::application()` is the entry point the
//! upstream 0.3.0 `examples/hello_world` uses, so we use it too.
//!
//! API note (2026-08-25): `Root` used to be the gpui-component wrapper view
//! and, on 0.5.1, did NOT expose `.bg(...)` — the background came from
//! `cx.theme().background` inside `Root::render`. On gpui-component 1.0.0
//! `Root` lives in `gpui-base` and does implement `Styled`, so `.bg(...)` is
//! available again. We still do NOT pass it: the spike keeps the
//! theme-painted background it had on 0.5.1, so the visual output of the
//! port does not change with the bump.

use std::collections::HashMap;

use gpui::*;
use gpui_component::{button::Button, button::ButtonVariants, Root};

use paperforge_core::backend::BackendState;
use paperforge_core::hotplug::Output;

mod ui;

pub struct Example;

impl Render for Example {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // Fake data wiring so the visual parity of the Sidebar port is
        // visible without booting the full hotplug + IPC stack. The
        // real consumers (Task #8 IPC + hotplug source) wire these
        // from observed state in a follow-up commit.
        let outputs = vec![
            Output {
                name: "HDMI-A-1".into(),
            },
            Output {
                name: "DP-1".into(),
            },
            Output {
                name: "eDP-1".into(),
            },
        ];
        let mut running = HashMap::new();
        running.insert("HDMI-A-1".into(), BackendState::Running);
        running.insert("DP-1".into(), BackendState::Running);
        running.insert("eDP-1".into(), BackendState::Paused);

        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .p_8()
            .gap_4()
            .child(ui::sidebar::sidebar(
                outputs,
                running,
                /* connected */ true,
                |name, _window, _cx| println!("[paperforge-gpu] open picker for {name}"),
            ))
            .child(
                Button::new("ok")
                    .primary()
                    .label("Hello from paperforge-gpu")
                    .on_click(|_, _, _| println!("Clicked!")),
            )
    }
}

fn main() {
    // Note: since GPUI 0.3.0 the `gpui` crate no longer contains the
    // platform backend (Wayland / X11 / macOS) — it only declares the
    // `Platform` trait. `Application::new()` was replaced by
    // `Application::with_platform(Rc<dyn Platform>)`, and the published
    // `gpui_platform` crate is the one that picks the backend for the
    // current target. `gpui_platform::application()` returns an app wired
    // to the real (non-headless) platform, which is what this spike needs.
    gpui_platform::application().run(move |cx| {
        // This must be called before using any GPUI Component features.
        gpui_component::init(cx);

        // 0.3.0 changed `App::open_window` to return a `Task` instead of a
        // `Result`, so the old `.expect("Failed to open window")` no longer
        // applies. We detach the task and log the failure, mirroring the
        // upstream 0.3.0 `examples/hello_world`.
        cx.open_window(WindowOptions::default(), |window, cx| {
            let view = cx.new(|_: &mut Context<Example>| Example);
            // Root is the first-level wrapper view on the window. It owns
            // the Sheet / Dialog / Notification layer state. We do NOT pass
            // `.bg(...)` here: the spike keeps the theme-painted background
            // it had on gpui-component 0.5.1 (see the API note above).
            cx.new(|cx| Root::new(view, window, cx))
        })
        .detach_and_log_err(cx);

        // Bring the window to the front on Wayland. Upstream 0.3.0 does the
        // same; 0.2.2's `Application::new()` did it implicitly.
        cx.activate(true);
    });
}
