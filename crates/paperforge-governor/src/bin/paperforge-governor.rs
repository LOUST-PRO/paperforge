//! `paperforge-governor` — the daemon.
//!
//! Polls the compositor and the process table, decides per output
//! whether the wallpaper must be paused, and applies the decision
//! with `SIGSTOP` / `SIGCONT`.
//!
//! ```text
//! paperforge-governor            # run the daemon
//! paperforge-governor --once     # evaluate once, print JSON, exit (signals nothing)
//! paperforge-governor --json     # one JSON line per poll
//! paperforge-governor --dry-run  # never signal: print what would be done
//! paperforge-governor --bench    # measure the cost of one poll
//! ```

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paperforge_core::fps_control::{FakeFpsController, FpsController};
use paperforge_governor::compositor::NiriCompositor;
use paperforge_governor::controller::{SignalController, SnapshotPidResolver};
use paperforge_governor::governor::{Governor, PauseState};
use paperforge_governor::policy::{poll_ms_from_env, GovernorPolicy};
use paperforge_governor::pressure::read_host_load;
use paperforge_governor::proc_scan::{default_wallpaper_names, scan, with_wallpaper_name};
use paperforge_governor::respawn::{default_playlists_dir, RotateScriptRespawner};
use tokio::signal::unix::{signal, SignalKind};

/// Default number of iterations of the `--bench` measurement.
const DEFAULT_BENCH_ITERATIONS: u32 = 20;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let once = args.iter().any(|a| a == "--once");
    let json = args.iter().any(|a| a == "--json");
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let bench_requested = args.iter().any(|a| a == "--bench");
    // `--bench [N]`: N iterations (default 20).
    let bench_iterations = args
        .iter()
        .position(|a| a == "--bench")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_BENCH_ITERATIONS);
    let help = args.iter().any(|a| a == "--help" || a == "-h");

    if help {
        println!(
            "paperforge-governor — pause the wallpaper nobody is looking at\n\n\
             Usage:\n  \
             paperforge-governor [--once] [--json] [--dry-run] [--bench [N]]\n\n\
             Options:\n  \
             --once      evaluate once, print the decision as JSON, exit (signals nothing)\n  \
             --json      print one JSON line per poll\n  \
             --dry-run   never signal: print what would be done\n  \
             --bench [N] measure the cost of one poll (N iterations) and exit\n  \
             -h, --help  show this help\n\n\
             Configuration (environment):\n  \
             PAPERFORGE_GOV_MODE                  aggressive|standard|conservative\n  \
             PAPERFORGE_GOV_PAUSE_ON_COMPILE      1 to pause every monitor during a heavy compile\n  \
             PAPERFORGE_GOV_PAUSE_ON_PRESSURE     1 to pause low-visibility monitors under pressure\n  \
             PAPERFORGE_GOV_PSI_IO_LIMIT         PSI io avg10 threshold, in percent\n  \
             PAPERFORGE_GOV_PSI_CPU_LIMIT        PSI cpu avg10 threshold, in percent\n  \
             PAPERFORGE_GOV_EXTREME               1 to enable the extreme-load level\n  \
             PAPERFORGE_GOV_RELEASE_ON_EXTREME    1 to kill the wallpaper of covered monitors under extreme load\n  \
             PAPERFORGE_GOV_PSI_IO_FULL_LIMIT     PSI io full avg10 threshold, in percent\n  \
             PAPERFORGE_GOV_PSI_CRITICAL          PSI io critical threshold, in percent\n  \
             PAPERFORGE_GOV_VRAM_LIMIT            iGPU VRAM threshold, in percent\n  \
             PAPERFORGE_GOV_GPU_BUSY_LIMIT        iGPU busy threshold, in percent\n  \
             PAPERFORGE_GOV_POLL_MS               poll period, in milliseconds\n  \
             PAPERFORGE_GOV_EXCLUDE_APP_IDS       Steam AppIDs not counted as a game (CSV)\n  \
             PAPERFORGE_GOV_ROTATE_SCRIPT         path of the wallpaper rotation script (release level)\n\n\
             Every setting also accepts its legacy name (LZT_WGOV_*), as a fallback."
        );
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let policy = GovernorPolicy::from_env();
    let poll_ms = poll_ms_from_env();

    if bench_requested {
        return bench(bench_iterations).await;
    }

    let mut wallpaper_names = default_wallpaper_names();
    if let Ok(path) = paperforge_core::lwe_locator::resolve() {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            wallpaper_names = with_wallpaper_name(wallpaper_names, name);
        }
    }

    let resolver = Arc::new(SnapshotPidResolver::new());
    let controller: Arc<dyn FpsController> = if dry_run {
        Arc::new(FakeFpsController::new())
    } else {
        Arc::new(SignalController::new(resolver.clone()))
    };

    let mut governor = Governor::new(
        policy.clone(),
        Arc::new(NiriCompositor::new()),
        Arc::clone(&resolver),
        controller,
    );
    governor = governor.with_wallpaper_names(wallpaper_names);

    tracing::info!(
        target: "paperforge",
        "governor: mode={} poll={poll_ms}ms compile={} pressure={} extreme={} release={} excluded_app_ids={:?} dry_run={dry_run}",
        policy.mode.as_str(),
        policy.pause_on_compile,
        policy.pause_on_pressure,
        policy.extreme,
        policy.release_on_extreme,
        policy.excluded_app_ids,
    );

    if once {
        let evaluation = governor.evaluate().await?;
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "mode": policy.mode.as_str(),
                "pause_on_compile": policy.pause_on_compile,
                "pause_on_pressure": policy.pause_on_pressure,
                "extreme": policy.extreme,
                "release_on_extreme": policy.release_on_extreme,
                "excluded_app_ids": policy.excluded_app_ids,
                "evaluation": evaluation,
            }))?
        );
        return Ok(());
    }

    let respawner = default_playlists_dir().and_then(RotateScriptRespawner::from_env);
    let mut released: BTreeSet<String> = BTreeSet::new();
    let mut pause_state = PauseState::new();

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    loop {
        tokio::select! {
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            _ = tokio::time::sleep(Duration::from_millis(poll_ms)) => {}
        }

        let evaluation = governor.evaluate().await?;
        if json {
            println!("{}", serde_json::to_string(&evaluation)?);
        }
        if let Err(e) = governor.apply(&mut pause_state, &evaluation).await {
            tracing::warn!(target: "paperforge", "governor: apply failed: {e}");
        }
        if let Some(respawner) = respawner.as_ref() {
            if let Err(e) = governor
                .apply_release(&mut released, &evaluation, Some(respawner))
                .await
            {
                tracing::warn!(target: "paperforge", "governor: release step failed: {e}");
            }
        }
    }

    tracing::info!(target: "paperforge", "governor: shutting down, resuming paused wallpapers");
    governor.resume_all(&pause_state).await;
    Ok(())
}

/// Measure the cost of one poll.
///
/// The measurement covers the two parts of a poll that touch the
/// operating system: the process scan (one pass over `/proc`) and the
/// host-load sample (PSI + iGPU). The compositor queries are not
/// included — they are IPC round-trips to another process, not work
/// this daemon does.
async fn bench(iterations: u32) -> anyhow::Result<()> {
    let iterations = iterations.max(1);

    let names = default_wallpaper_names();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();

    // Warm the page cache so the first iteration is not an outlier.
    let _ = scan(std::path::Path::new("/proc"), true, &names);

    let mut scan_ms = Vec::with_capacity(iterations as usize);
    let mut load_ms = Vec::with_capacity(iterations as usize);
    for _ in 0..iterations {
        let started = Instant::now();
        let _ = scan(std::path::Path::new("/proc"), true, &names);
        scan_ms.push(started.elapsed().as_secs_f64() * 1000.0);

        let started = Instant::now();
        let _ = read_host_load(std::path::Path::new("/proc"), std::path::Path::new("/sys"));
        load_ms.push(started.elapsed().as_secs_f64() * 1000.0);
    }

    let mut sorted_scan = scan_ms.clone();
    sorted_scan.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut sorted_load = load_ms.clone();
    sorted_load.sort_by(|a, b| a.partial_cmp(b).unwrap());

    let median = |values: &[f64]| values[values.len() / 2];
    let p95 = |values: &[f64]| values[(values.len() as f64 * 0.95) as usize % values.len()];

    println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
            "iterations": iterations,
            "proc_scan_ms": {
                "median": median(&sorted_scan),
                "p95": p95(&sorted_scan),
                "min": sorted_scan.first(),
                "max": sorted_scan.last(),
            },
            "host_load_ms": {
                "median": median(&sorted_load),
                "p95": p95(&sorted_load),
            },
            "poll_ms_total": median(&sorted_scan) + median(&sorted_load),
        }))?
    );
    Ok(())
}
