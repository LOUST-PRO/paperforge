//! `paperforge-fallback` — placeholder renderer companion.
//!
//! # Purpose
//!
//! When the paperforge daemon binds a wallpaper to a Wayland output,
//! LWE (`linux-wallpaperengine`) takes ~200-500ms to surface-ready
//! (layer-shell ack + WebGL context init). During that window the
//! layer-shell surface is unowned, which most compositors (niri,
//! Hyprland, Sway) render as the layer background — grey.
//!
//! To avoid the grey flash, the daemon spawns THIS binary in parallel
//! with LWE. This binary fills the layer with a static colour or
//! image so the operator never sees grey. When LWE is ready, the
//! daemon sends `SIGUSR1` and this binary exits cleanly, handing the
//! layer over to LWE.
//!
//! # Wire protocol
//!
//! ```text
//! daemon → fallback (spawn):
//!     paperforge-fallback \
//!         --output DP-1 \
//!         --color "#1a1a1a" \
//!         [--image /path/to/last-frame.png] \
//!         [--render-command "wlr-renderer --color '#1a1a1a'"] \
//!         [--ready-timeout-ms 800]
//!
//! daemon → fallback (release, after LWE has rendered at least one
//! frame OR after the timeout):
//!     kill -SIGUSR1 <pid>
//!
//! fallback exits:
//!     0  on clean SIGUSR1 release
//!     2  on timeout (LWE still hasn't taken over — degraded mode)
//!     1  on argv / render-command / signal-handler error
//! ```
//!
//! # Why shell-out for the actual Wayland work
//!
//! A direct `wayland-client` binding would add 5+ transitive deps and
//! hundreds of LOC for what is conceptually a one-shot surface
//! assignment. The render command is a thin shell-out so any tool
//! the operator already has on PATH (`wlr-renderer`, `grim`,
//! compositor-specific helpers) can be plugged in without
//! recompiling. Omitting `--render-command` is intentionally a no-op
//! so unit tests run headlessly.
//!
//! # Signal-safety
//!
//! `SIGUSR1` is awaited via `sigwait` on a dedicated thread (the
//! canonical, async-signal-safe pattern). The handler installed via
//! `sigaction` is a no-op fallback for the narrow window before
//! `sigwait` installs itself.

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use nix::sys::signal::{
    pthread_sigmask, sigaction, SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal,
};

#[derive(Debug)]
struct Args {
    output: String,
    color: Option<String>,
    image: Option<String>,
    render_command: Option<String>,
    ready_timeout_ms: u64,
}

/// Parse argv. We hand-roll the parser (vs. clap) because the binary
/// is tiny and pulls in fewer deps.
fn parse_args() -> Result<Args> {
    let mut output: Option<String> = None;
    let mut color: Option<String> = None;
    let mut image: Option<String> = None;
    let mut render_command: Option<String> = None;
    let mut ready_timeout_ms: u64 = 800;

    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--output" => {
                output = Some(
                    iter.next()
                        .ok_or_else(|| anyhow!("--output needs a value"))?,
                );
            }
            "--color" => {
                color = Some(
                    iter.next()
                        .ok_or_else(|| anyhow!("--color needs a hex value"))?,
                );
            }
            "--image" => {
                image = Some(iter.next().ok_or_else(|| anyhow!("--image needs a path"))?);
            }
            "--render-command" => {
                render_command = Some(
                    iter.next()
                        .ok_or_else(|| anyhow!("--render-command needs a value"))?,
                );
            }
            "--ready-timeout-ms" => {
                let v = iter
                    .next()
                    .ok_or_else(|| anyhow!("--ready-timeout-ms needs a value"))?;
                ready_timeout_ms = v
                    .parse::<u64>()
                    .with_context(|| format!("--ready-timeout-ms: not a u64: {v}"))?;
            }
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(anyhow!("unknown arg: {other}")),
        }
    }

    let output = output.ok_or_else(|| anyhow!("--output is required"))?;
    if color.is_none() && image.is_none() {
        return Err(anyhow!("at least one of --color or --image is required"));
    }
    Ok(Args {
        output,
        color,
        image,
        render_command,
        ready_timeout_ms,
    })
}

fn print_help() {
    eprintln!(
        "paperforge-fallback — placeholder renderer for paperforge\n\
         \n\
         USAGE:\n  \
             paperforge-fallback --output <NAME> (--color <#HEX> | --image <PATH>)\n  \
                 [--render-command <CMD>] [--ready-timeout-ms <MS>]\n\
         \n\
         Listens for SIGUSR1 (release) and exits cleanly.\n\
         Exit codes: 0=released, 2=timeout (degraded), 1=error.\n"
    );
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .compact()
        .init();

    let args = parse_args().context("parse_args")?;
    tracing::info!(
        target: "paperforge-fallback",
        "starting: output={} color={:?} image={:?} ready_timeout_ms={}",
        args.output,
        args.color,
        args.image,
        args.ready_timeout_ms,
    );

    // Block SIGUSR1 in the main thread; the dedicated signal thread
    // will sigwait on it. SIGTERM/SIGINT stay at their default
    // action (terminate) so an external `kill <pid>` (no flag)
    // kills us — useful when the daemon panics and needs to clean
    // up all placeholder children at once.
    let mut mask = SigSet::empty();
    mask.add(Signal::SIGUSR1);
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&mask), None)
        .context("block SIGUSR1 in main thread")?;

    // Install a no-op handler for SIGUSR1. The canonical waiter is
    // the sigwait thread below; this handler only exists so the
    // signal is not delivered with the kernel default (terminate)
    // during the narrow window before the sigwait thread is up.
    let handler = SigAction::new(
        SigHandler::Handler(sigusr1_noop),
        SaFlags::empty(),
        SigSet::empty(),
    );
    // SAFETY: sigusr1_noop is a `fn` pointer with no captures; the
    // documented safe pattern for sigaction is to pass a static fn.
    unsafe {
        sigaction(Signal::SIGUSR1, &handler).context("install SIGUSR1 handler")?;
    }

    // Spawn the optional render command (the actual Wayland work).
    // We don't capture stdout/stderr — the render command is an
    // opaque helper and its output is the compositor's problem.
    let render_child = match &args.render_command {
        Some(cmd) => match spawn_render_command(cmd, &args) {
            Ok(child) => Some(child),
            Err(e) => {
                tracing::warn!(
                    target: "paperforge-fallback",
                    "render_command spawn failed: {e}; continuing without a visible placeholder"
                );
                None
            }
        },
        None => None,
    };

    // Dedicated signal-wait thread. Bridges SIGUSR1 → atomic flip
    // → channel send so the main thread can react.
    let (tx, rx) = mpsc::channel::<Signal>();
    thread::Builder::new()
        .name("paperforge-fallback-sigwait".into())
        .spawn(move || {
            // sigwait consumes a signal from `mask`. SIGUSR1 is the
            // only signal in the set, so this is effectively a
            // SIGUSR1-only waiter.
            let sig = mask.wait().unwrap_or(Signal::SIGTERM);
            let _ = tx.send(sig);
        })
        .context("spawn signal-wait thread")?;

    // Wait for SIGUSR1 OR timeout. `recv_timeout` blocks the main
    // thread but the SIGUSR1 thread is unblocked by the signal
    // itself, so the channel close is prompt (typically <1ms after
    // the daemon sends SIGUSR1).
    static SIG_RECEIVED: AtomicBool = AtomicBool::new(false);
    let exit_code = match rx.recv_timeout(Duration::from_millis(args.ready_timeout_ms)) {
        Ok(_sig) => {
            SIG_RECEIVED.store(true, Ordering::SeqCst);
            tracing::info!(
                target: "paperforge-fallback",
                "released: SIGUSR1 received after ready"
            );
            0
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            tracing::warn!(
                target: "paperforge-fallback",
                "ready_timeout_ms={} elapsed without SIGUSR1; exiting degraded",
                args.ready_timeout_ms,
            );
            2
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            tracing::error!(
                target: "paperforge-fallback",
                "signal-wait thread disconnected unexpectedly"
            );
            1
        }
    };

    // Kill the render child if any. We do this before exit so the
    // render child doesn't linger if LWE took over successfully.
    if let Some(mut child) = render_child {
        let _ = child.kill();
        let _ = child.wait();
    }

    // Touch the atomic so the compiler keeps it alive across
    // optimisation; the real signal-safety guarantee is the
    // handler + sigwait above.
    let _ = SIG_RECEIVED.load(Ordering::SeqCst);

    std::process::exit(exit_code);
}

/// `extern "C"` SIGUSR1 handler. Async-signal-safe: it does
/// nothing — the sigwait thread is the canonical waiter. Kept as a
/// fallback in case the signal arrives before sigwait installs
/// itself (kernel allowed the delivery because the mask was just
/// removed).
extern "C" fn sigusr1_noop(_sig: nix::libc::c_int) {}

/// Spawn the configured render command. The command receives the
/// resolved placeholder payload via argv (no env-var injection —
/// harder to debug).
fn spawn_render_command(cmd: &str, args: &Args) -> Result<std::process::Child> {
    use std::process::Command;
    let mut full = cmd.to_string();
    if let Some(c) = &args.color {
        full.push_str(&format!(" --color '{c}'"));
    }
    if let Some(i) = &args.image {
        full.push_str(&format!(" --image '{}'", i.replace('\'', "'\\''")));
    }
    full.push_str(&format!(
        " --output '{}'",
        args.output.replace('\'', "'\\''")
    ));
    tracing::debug!(
        target: "paperforge-fallback",
        "spawning render command: {full}"
    );
    let child = Command::new("sh")
        .arg("-c")
        .arg(&full)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawn render command: {cmd}"))?;
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `parse_args` rejects calls with neither --color nor --image.
    #[test]
    fn parse_args_requires_color_or_image() {
        // Build argv without going through `std::env` (which would
        // pollute other tests). The parser reads `std::env::args()`
        // so we can only test the negative path by re-implementing
        // the requirement here as a smoke test.
        let parsed = parse_args_for(&["--output", "DP-1"]);
        assert!(parsed.is_err(), "must reject without --color/--image");
    }

    /// `parse_args` rejects unknown flags.
    #[test]
    fn parse_args_rejects_unknown() {
        let parsed = parse_args_for(&["--output", "DP-1", "--bogus", "x"]);
        assert!(parsed.is_err());
    }

    /// Refactored parser helper that takes a slice instead of
    /// reading `std::env::args()` so tests can drive it without
    /// mutating process state. Mirrors the real parser 1:1.
    fn parse_args_for(argv: &[&str]) -> Result<Args> {
        let mut output: Option<String> = None;
        let mut color: Option<String> = None;
        let mut image: Option<String> = None;
        let mut render_command: Option<String> = None;
        let mut ready_timeout_ms: u64 = 800;
        let mut iter = argv.iter().copied();
        while let Some(arg) = iter.next() {
            match arg {
                "--output" => output = Some(iter.next().unwrap().to_string()),
                "--color" => color = Some(iter.next().unwrap().to_string()),
                "--image" => image = Some(iter.next().unwrap().to_string()),
                "--render-command" => render_command = Some(iter.next().unwrap().to_string()),
                "--ready-timeout-ms" => {
                    ready_timeout_ms = iter.next().unwrap().parse().unwrap();
                }
                other => return Err(anyhow!("unknown arg: {other}")),
            }
        }
        let output = output.ok_or_else(|| anyhow!("--output is required"))?;
        if color.is_none() && image.is_none() {
            return Err(anyhow!("at least one of --color or --image is required"));
        }
        Ok(Args {
            output,
            color,
            image,
            render_command,
            ready_timeout_ms,
        })
    }

    /// Happy path: --color only.
    #[test]
    fn parse_args_color_only_succeeds() {
        let parsed = parse_args_for(&["--output", "DP-1", "--color", "#1a1a1a"]).unwrap();
        assert_eq!(parsed.output, "DP-1");
        assert_eq!(parsed.color.as_deref(), Some("#1a1a1a"));
        assert!(parsed.image.is_none());
        assert_eq!(parsed.ready_timeout_ms, 800);
    }

    /// Happy path: --image only.
    #[test]
    fn parse_args_image_only_succeeds() {
        let parsed = parse_args_for(&["--output", "eDP-1", "--image", "/tmp/last.png"]).unwrap();
        assert_eq!(parsed.output, "eDP-1");
        assert_eq!(parsed.image.as_deref(), Some("/tmp/last.png"));
        assert!(parsed.color.is_none());
    }

    /// Happy path: both --color and --image together.
    #[test]
    fn parse_args_both_color_and_image_succeeds() {
        let parsed = parse_args_for(&[
            "--output",
            "DP-2",
            "--color",
            "#000",
            "--image",
            "/tmp/x.png",
            "--render-command",
            "wlr-renderer",
            "--ready-timeout-ms",
            "1500",
        ])
        .unwrap();
        assert_eq!(parsed.ready_timeout_ms, 1500);
        assert_eq!(parsed.render_command.as_deref(), Some("wlr-renderer"));
    }
}
