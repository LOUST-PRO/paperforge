//! Test-only helpers shared by the crate's unit tests.
//!
//! Everything here is compiled exclusively under `cfg(test)`: nothing
//! in this module ships in a release build.

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};

/// A PID that cannot exist on any Linux host.
///
/// Linux caps the PID space at `PID_MAX_LIMIT` (4 Mi = 4 194 304,
/// `kernel/pid.c`); `/proc/sys/kernel/pid_max` cannot be raised past
/// it. `i32::MAX` (2 147 483 647) is therefore unreachable.
///
/// A "big-ish" literal such as `2_999_999` is NOT unreachable: it is
/// a perfectly allocatable PID on any host whose `pid_max` is the
/// 64-bit default of 4 Mi — including the operator's laptop. Using
/// one made the tests host-dependent (the same test passed on a CI
/// runner with `pid_max` 32 768 and failed locally) and made a dead
/// PID that happened to be alive invisible to `prune_dead_pids`.
///
/// If a test needs a PID that *was* alive (so the number could be
/// recycled by the kernel), spawn a real child, kill it and `wait()`
/// for it — see `backend::tests::pid_is_backend_kind_returns_false_for_dead_pid`.
pub const DEAD_PID: i32 = i32::MAX;

/// Spawn a stub process whose `argv[0]` carries the LWE pattern.
///
/// The daemon identifies its wallpapers by matching the `argv[0]` of
/// the tracked PID against the `linux-wallpaperengine` pattern (the
/// PID-recycling defence in `backend::pid_state_quick`). The tests
/// used to fake that by writing a shell script into `/tmp` and
/// exec'ing it:
///
/// ```text
/// #!/usr/bin/env bash
/// exec -a linux-wallpaperengine-test /bin/sleep 60
/// ```
///
/// That pattern was the source of the intermittent `ETXTBSY` ("Text
/// file busy") test failures: writing a file and exec'ing it while
/// another thread — or another *test binary*, e.g. the self-hosted
/// CI runner executing the same suite on the same host — still holds
/// the inode open for writing makes the kernel refuse the exec
/// (`i_writecount > 0`). It also leaked one file per test into
/// `/tmp` on every run.
///
/// `std::os::unix::process::CommandExt::arg0` rewrites `argv[0]`
/// directly, so no file is needed at all: the stub is `sleep` with a
/// decorated `argv[0]`, and the ETXTBSY class disappears instead of
/// being retried around.
///
/// The returned [`Child`] must be reaped by the caller (`wait()`),
/// otherwise the stub lingers as a zombie.
pub fn spawn_lwe_stub(argv0: &str, seconds: u64) -> Child {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("/bin/sleep");
    cmd.arg(seconds.to_string());
    cmd.arg0(argv0);
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    cmd.spawn().expect("spawn lwe stub")
}

/// A unique path for a helper script that has to exist on disk.
///
/// Some tests need a real executable file (the backend spawns it as
/// if it were the LWE binary). The path is unique per process AND per
/// call: two test binaries running the same suite on the same host —
/// the local one and the self-hosted CI runner — must never pick the
/// same path, or one of them rewrites the file while the other is
/// exec'ing it (`ETXTBSY`).
pub fn unique_script_path(label: &str) -> PathBuf {
    unique_path(label, "sh")
}

/// A unique path for a scratch file, unique per process AND per call.
///
/// Same rationale as [`unique_script_path`]: a fixed name in the
/// shared `/tmp` is shared state between two test binaries running
/// the same suite on the same host.
///
/// The name carries the PID, a per-process counter AND a
/// nanosecond timestamp. The counter alone is not enough: it is
/// per-module, so two modules in the same binary can hand out the
/// same value, and two binaries can hand out the same value for the
/// same template. The timestamp makes the name unique by
/// construction, whatever the counter does.
pub fn unique_path(label: &str, ext: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!(
        "paperforge-{label}-{}-{seq}-{nanos}.{ext}",
        std::process::id()
    ))
}

/// Write an executable helper script **without ever holding a
/// write-open fd on it in this (multi-threaded) process**.
///
/// # Why not `std::fs::write`
///
/// `std::fs::write` opens the file `O_WRONLY`, writes, and closes it.
/// The `close()` only drops *one* reference to the underlying
/// `struct file`; the inode's write counter (`i_writecount`) is
/// decremented when the `struct file` is *released*, not when the fd
/// is closed. A `fork()` — which every `Command::spawn` does — copies
/// the fd table, so the write fd gains a second reference in the
/// child. If that `fork()` lands between the `open()` and the
/// `close()` of a *different* thread's write, the inode keeps
/// `i_writecount > 0` even though this process believes it closed
/// the file. The kernel then refuses to `execve()` that path with
/// `ETXTBSY` ("Text file busy").
///
/// That is exactly the failure this suite hit: it appeared only when
/// several test binaries ran the same suite concurrently (the local
/// run plus the self-hosted CI runner on the same laptop), it rotated
/// between different call sites, and making the *paths* unique did
/// not help — the collision is between the writer and an unrelated
/// `fork()`, not between two writers of the same path.
///
/// The reproduction is deterministic: open the file for writing,
/// `fork()` (the child keeps the inherited fd without `exec`ing),
/// close the parent's fd, then `execve()` the file → `ETXTBSY`; skip
/// the `fork()` and the same `execve()` succeeds.
///
/// # The fix
///
/// Write the script from a short-lived child (`/bin/sh -c …`) so the
/// write fd only ever exists in a process that exits immediately. The
/// child is reaped before this function returns, so by the time the
/// caller `execve()`s the script the inode's write counter is back to
/// zero — and no `fork()` in this process can inherit a fd that was
/// never open here.
///
/// The body and the path travel as `argv` (`$1`, `$2`), so no quoting
/// or escaping hazard exists.
pub fn write_exec_script(path: &Path, body: &str) -> std::io::Result<()> {
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"")
        .arg("sh") // $0
        .arg(body) // $1
        .arg(path) // $2
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "write_exec_script failed for {}",
            path.display()
        )));
    }
    Ok(())
}

/// The `argv[0]` pattern the daemon matches to recognise one of its
/// own wallpapers (the PID-recycling defence in
/// `backend::pid_is_backend_kind`).
pub const LWE_ARGV0_PATTERN: &str = "linux-wallpaperengine";

/// Wait until `/proc/<pid>/cmdline` contains `needle`.
///
/// The stubs rename their `argv[0]` (`exec -a NAME …`, or
/// `CommandExt::arg0` for the file-less variant), and the kernel only
/// reflects that in `/proc/<pid>/cmdline` once the renamed process is
/// scheduled. A fixed sleep is a race: under load — several test
/// binaries running the same suite on one host — 50 ms is not always
/// enough, and the assertion then fails on a process that is perfectly
/// alive.
///
/// Polling the condition the test actually depends on removes the
/// race *and* returns as soon as the condition holds.
///
/// Returns `true` when the needle showed up before the timeout.
pub fn wait_for_cmdline(pid: i32, needle: &str, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            if String::from_utf8_lossy(&raw).contains(needle) {
                return true;
            }
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// Wait for the stub spawned by [`spawn_lwe_stub`] to expose the LWE
/// pattern in its cmdline.
///
/// Panics with a diagnostic message if the pattern never shows up, so
/// a failure points at the cmdline instead of at the assertion that
/// happened to read it.
pub fn wait_for_lwe_cmdline(pid: i32) {
    assert!(
        wait_for_cmdline(pid, LWE_ARGV0_PATTERN, std::time::Duration::from_secs(5)),
        "PID {pid} never exposed the LWE pattern in /proc/{pid}/cmdline"
    );
}
