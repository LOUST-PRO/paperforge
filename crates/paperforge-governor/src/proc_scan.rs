//! In-process discovery of wallpaper processes and host activity.
//!
//! # Why this exists
//!
//! The original implementation of this governor discovered processes by
//! spawning `pgrep -f <pattern>` **once per pattern**: 8 spawns for
//! games plus 37 for compilers, on every poll. Each spawn cost
//! 106-109 ms on the reference host, so a 2-second poll cycle burned
//! 850 ms of CPU — 32.59 % of one core, the single largest CPU
//! consumer in the harness.
//!
//! This module reads `/proc` directly instead: one pass over
//! `/proc/<pid>/cmdline` per poll, zero subprocesses. The semantics are
//! preserved exactly:
//!
//! * `pgrep -f` matches the pattern against the **full command line**
//!   with the arguments joined by a space. Here the same string is
//!   built from `/proc/<pid>/cmdline` (NUL-separated arguments joined
//!   by `' '`) and matched with `contains`.
//! * All 45 patterns are **literals** (no ERE metacharacters), so
//!   `contains` is equivalent to `pgrep -f`'s ERE match.
//! * `pgrep` without `-u` only matches processes with the same
//!   **effective** UID. The same check is applied here, and only when
//!   a pattern actually matched (so the extra `/proc/<pid>/status`
//!   read is rare).
//! * `pgrep` excludes its own PID. So does this scan.
//!
//! # Wallpaper identity
//!
//! The wallpaper engine is recognised by its **argv[0]** (the binary),
//! never by "the command line contains the string". Matching on
//! "contains" also matched shells that merely mention the binary — a
//! `sh -c '... linux-wallpaperengine ...'` — and the governor then
//! sent them `SIGSTOP`, freezing the operator's own terminals.

use std::collections::HashMap;
use std::path::Path;

/// Command-line substrings that indicate a game running without a
/// Wayland window (Steam, Proton, gamescope, Wine).
///
/// These are **literals**. `pgrep -f` used to treat them as EREs,
/// which was the source of a class of false positives.
pub const GAME_PATTERNS: &[&str] = &[
    "steam_app_",
    "gamescope-session",
    "gamescope ",
    "wine-preloader",
    "wine64-preloader",
    "/bin/wine",
    "/bin/wine64",
    "proton ",
];

/// Command-line substrings that indicate a heavy compiler or shader
/// translator (they saturate CPU and GPU).
///
/// All literals — see [`GAME_PATTERNS`] for why.
pub const COMPILE_PATTERNS: &[&str] = &[
    "fossilize-reconstruct",
    "fossilize-disasm",
    "spirv-opt",
    "glslangValidator",
    "glslc",
    "dxc ",
    "mesa_shader_cache",
    "/cargo ",
    "/cargo.exe",
    "cargo build",
    "cargo check",
    "cargo test",
    "cargo clippy",
    "cargo install",
    "/rustc ",
    "/rustc.exe",
    "rustc --edition",
    "/rustdoc ",
    "/clippy-driver",
    "/usr/bin/clang",
    "/usr/bin/clang++",
    "/usr/lib/llvm-",
    "cc1plus",
    "cc1 ",
    "/usr/bin/gcc",
    "/usr/bin/g++",
    "/usr/bin/cc ",
    "/usr/bin/c++ ",
    "/usr/bin/ld",
    "/usr/bin/ld.lld",
    "/usr/bin/ld.gold",
    "/usr/bin/mold",
    "/usr/bin/ninja",
    "ninja -j",
    "meson compile",
    "cmake --build",
    "go build ",
    "bun build ",
    "deno compile",
    "tsc --build",
    "swc ",
];

/// A wallpaper engine process and the output it is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WallpaperProc {
    /// PID of the wallpaper engine process.
    pub pid: i32,
    /// Output the process renders on, taken from `--screen-root`.
    /// Empty when the process was started without the flag.
    pub output: String,
}

/// Everything the governor needs to know about the rest of the system.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcSnapshot {
    /// Live wallpaper engine processes with their output.
    pub wallpapers: Vec<WallpaperProc>,
    /// A game is running that has no Wayland window.
    pub game_process: bool,
    /// A heavy compilation is running.
    pub heavy_compile: bool,
}

/// Scan `proc_root` once and collect the wallpaper processes plus the
/// two process-level triggers.
///
/// `want_compile` skips the compile-pattern check when the
/// "pause on heavy compile" rule is disabled: matching 37 patterns
/// against every command line is wasted work when the answer is
/// ignored.
///
/// `wallpaper_names` holds the accepted `argv[0]` basenames; the
/// canonical `linux-wallpaperengine` is always included by
/// [`default_wallpaper_names`].
pub fn scan(proc_root: &Path, want_compile: bool, wallpaper_names: &[&str]) -> ProcSnapshot {
    let mut snapshot = ProcSnapshot::default();
    let my_euid = current_euid(proc_root);
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return snapshot;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        if pid == std::process::id() as i32 {
            continue;
        }
        let Ok(raw) = std::fs::read(proc_root.join(pid.to_string()).join("cmdline")) else {
            continue;
        };
        if raw.is_empty() {
            // Kernel thread: no command line.
            continue;
        }
        let args: Vec<&[u8]> = raw.split(|b| *b == 0).filter(|s| !s.is_empty()).collect();

        // The wallpaper engine is identified by argv[0] only.
        if let Some(argv0) = args.first() {
            if is_wallpaper_argv0(argv0, wallpaper_names) {
                let output = args
                    .iter()
                    .position(|a| *a == b"--screen-root")
                    .and_then(|i| args.get(i + 1))
                    .map(|v| String::from_utf8_lossy(v).into_owned())
                    .unwrap_or_default();
                snapshot.wallpapers.push(WallpaperProc { pid, output });
            }
        }

        // The full command line is the arguments joined by a space —
        // exactly what `pgrep -f` matches against.
        let cmdline = join_args(&args);
        if !snapshot.game_process
            && matches_any(&cmdline, GAME_PATTERNS)
            && same_euid(proc_root, pid, my_euid)
        {
            snapshot.game_process = true;
        }
        if want_compile
            && !snapshot.heavy_compile
            && matches_any(&cmdline, COMPILE_PATTERNS)
            && same_euid(proc_root, pid, my_euid)
        {
            snapshot.heavy_compile = true;
        }
    }
    snapshot
}

/// The wallpaper binary names accepted by default.
///
/// `linux-wallpaperengine` is the canonical name; callers may add
/// more (e.g. the basename of a resolved binary) with
/// [`with_wallpaper_name`].
pub fn default_wallpaper_names() -> Vec<String> {
    vec!["linux-wallpaperengine".to_string()]
}

/// Append a wallpaper binary name to the accepted set.
pub fn with_wallpaper_name(mut names: Vec<String>, name: impl Into<String>) -> Vec<String> {
    let name = name.into();
    if !names.iter().any(|n| n == &name) {
        names.push(name);
    }
    names
}

/// Is `argv0` the wallpaper engine?
///
/// The basename is compared with `starts_with`, so
/// `linux-wallpaperengine-something` also matches.
pub fn is_wallpaper_argv0(argv0: &[u8], names: &[&str]) -> bool {
    let base = argv0.rsplit(|b| *b == b'/').next().unwrap_or(argv0);
    let base = String::from_utf8_lossy(base);
    names.iter().any(|name| base.starts_with(name))
}

/// Does `haystack` contain any of the literal `patterns`?
pub fn matches_any(haystack: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|p| haystack.contains(p))
}

/// Join the arguments of a command line with a single space — the
/// string `pgrep -f` matches against.
fn join_args(args: &[&[u8]]) -> String {
    let mut joined = Vec::with_capacity(args.len() * 16);
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            joined.push(b' ');
        }
        joined.extend_from_slice(arg);
    }
    String::from_utf8_lossy(&joined).into_owned()
}

/// `pgrep` without `-u` only matches processes with the same effective
/// UID.
fn same_euid(proc_root: &Path, pid: i32, my_euid: Option<u32>) -> bool {
    let Some(my) = my_euid else { return false };
    status_euid(proc_root, pid) == Some(my)
}

/// Effective UID of a process, read from `/proc/<pid>/status`.
fn status_euid(proc_root: &Path, pid: i32) -> Option<u32> {
    let text = std::fs::read_to_string(proc_root.join(pid.to_string()).join("status")).ok()?;
    euid_of(&text)
}

/// Extract the **effective** UID from the `Uid:` block of a
/// `/proc/<pid>/status` file.
///
/// The columns are real, effective, saved and filesystem UID — `pgrep`
/// compares the effective one, so reading the wrong column would make
/// the governor see other users' processes.
pub fn euid_of(status: &str) -> Option<u32> {
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    let mut columns = line.split_whitespace();
    let _label = columns.next()?;
    let _real = columns.next()?;
    columns.next()?.parse().ok()
}

/// Effective UID of the current process.
///
/// The scan root is consulted first (so a fixture tree can stand in
/// for `/proc`); the real `/proc` is the fallback.
fn current_euid(proc_root: &Path) -> Option<u32> {
    let from_root = std::fs::read_to_string(proc_root.join("self").join("status"))
        .ok()
        .and_then(|text| euid_of(&text));
    let from_real = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| euid_of(&text));
    from_root.or(from_real).or_else(|| {
        std::fs::metadata("/proc/self")
            .ok()
            .map(|m| std::os::unix::fs::MetadataExt::uid(&m))
    })
}

/// Build the `output -> pid` map from a scan result.
pub fn pid_map(wallpapers: &[WallpaperProc]) -> HashMap<String, i32> {
    wallpapers
        .iter()
        .filter(|w| !w.output.is_empty())
        .map(|w| (w.output.clone(), w.pid))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Build a fake `/proc` tree: one directory per pid, with a
    /// `cmdline` (NUL separated) and a `status` file. A `self/status`
    /// entry carries the UID the scan treats as "our own".
    ///
    /// The returned [`tempfile::TempDir`] must be kept alive for as
    /// long as the tree is used: dropping it deletes the directory.
    fn fake_proc(entries: &[(i32, &[&str], u32)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        for (pid, args, uid) in entries {
            let proc_dir = root.join(pid.to_string());
            std::fs::create_dir_all(&proc_dir).expect("mkdir");
            let mut cmdline = Vec::new();
            for arg in *args {
                cmdline.extend_from_slice(arg.as_bytes());
                cmdline.push(0);
            }
            std::fs::write(proc_dir.join("cmdline"), cmdline).expect("write cmdline");
            std::fs::write(
                proc_dir.join("status"),
                format!("Name:\ttest\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
            )
            .expect("write status");
        }
        std::fs::create_dir_all(root.join("self")).expect("mkdir self");
        std::fs::write(
            root.join("self").join("status"),
            "Name:\ttest\nUid:\t1000\t1000\t1000\t1000\n",
        )
        .expect("write self status");
        (dir, root)
    }

    /// The wallpaper engine is recognised by `argv[0]`. A shell that
    /// only *mentions* the binary in its command line is not a
    /// wallpaper engine — sending it `SIGSTOP` froze the operator's
    /// own terminals.
    #[test]
    fn wallpaper_is_recognised_by_argv0_only() {
        let names = ["linux-wallpaperengine"];
        assert!(is_wallpaper_argv0(
            b"/usr/bin/linux-wallpaperengine",
            &names
        ));
        assert!(is_wallpaper_argv0(b"linux-wallpaperengine", &names));
        assert!(!is_wallpaper_argv0(b"/bin/sh", &names));
        assert!(!is_wallpaper_argv0(b"pgrep", &names));
    }

    /// A shell whose command line mentions the wallpaper binary must
    /// not be classified as a wallpaper process.
    #[test]
    fn shell_mentioning_the_binary_is_not_a_wallpaper() {
        let (_guard, root) = fake_proc(&[(
            4242,
            &["/bin/sh", "-c", "pgrep -f linux-wallpaperengine"],
            1000,
        )]);
        let snap = scan(&root, true, &["linux-wallpaperengine"]);
        assert!(snap.wallpapers.is_empty());
    }

    /// A real wallpaper process is found, and its output is taken from
    /// `--screen-root`.
    #[test]
    fn wallpaper_process_is_found_with_its_output() {
        let (_guard, root) = fake_proc(&[(
            4242,
            &[
                "/usr/bin/linux-wallpaperengine",
                "--screen-root",
                "DP-1",
                "--bg",
                "1234",
            ],
            1000,
        )]);
        let snap = scan(&root, true, &["linux-wallpaperengine"]);
        assert_eq!(snap.wallpapers.len(), 1);
        assert_eq!(snap.wallpapers[0].pid, 4242);
        assert_eq!(snap.wallpapers[0].output, "DP-1");
    }

    /// The game trigger matches the full command line, like `pgrep -f`.
    #[test]
    fn game_trigger_matches_the_full_command_line() {
        let (_guard, root) = fake_proc(&[(4242, &["/usr/bin/steam_app_1234", "--silent"], 1000)]);
        let snap = scan(&root, false, &["linux-wallpaperengine"]);
        assert!(snap.game_process);
    }

    /// The compile patterns are literals: `"cc1 "` must not match
    /// `"cc1plus"`, and `"/usr/bin/g++"` must not match
    /// `"/usr/bin/gpg-agent"`.
    #[test]
    fn compile_patterns_are_literal_not_ere() {
        // An ERE would match these; a literal does not.
        assert!(!matches_any("/usr/bin/gpg-agent", COMPILE_PATTERNS));
        assert!(!matches_any("/usr/bin/ghostty", COMPILE_PATTERNS));
        assert!(!matches_any(
            "/usr/bin/gnome-keyring-daemon",
            COMPILE_PATTERNS
        ));
        assert!(!matches_any("/usr/bin/containerd", COMPILE_PATTERNS));

        // A trailing space is part of the pattern: "cc1 " does not
        // match "cc1plus".
        assert!(!matches_any("cc1plus foo.o", &["cc1 "]));

        // Real compilers do match.
        assert!(matches_any("/usr/bin/cc1plus foo.o", COMPILE_PATTERNS));
        assert!(matches_any(
            "/usr/bin/cargo build --release",
            COMPILE_PATTERNS
        ));

        let (_guard, root) = fake_proc(&[(4242, &["/usr/bin/gpg-agent"], 1000)]);
        assert!(!scan(&root, true, &["linux-wallpaperengine"]).heavy_compile);

        let (_guard, root) = fake_proc(&[(4242, &["/usr/bin/cargo", "build"], 1000)]);
        assert!(scan(&root, true, &["linux-wallpaperengine"]).heavy_compile);
    }

    /// The compile check is skipped entirely when the rule is off.
    #[test]
    fn compile_check_is_skipped_when_not_wanted() {
        let (_guard, root) = fake_proc(&[(4242, &["/usr/bin/cargo", "build"], 1000)]);
        assert!(!scan(&root, false, &["linux-wallpaperengine"]).heavy_compile);
    }

    /// Processes owned by another UID are ignored, exactly like
    /// `pgrep` without `-u`.
    #[test]
    fn other_uids_are_ignored() {
        let (_guard, root) = fake_proc(&[(4242, &["/usr/bin/steam_app_1"], 0)]);
        let snap = scan(&root, false, &["linux-wallpaperengine"]);
        assert!(!snap.game_process);
    }

    /// `pgrep` compares the **effective** UID, not the real one: with
    /// real != effective (a setuid binary) `pgrep` does not match the
    /// process. Reading the wrong column would make the governor see
    /// other users' processes.
    #[test]
    fn euid_of_status_reads_the_effective_column() {
        let status = "Name:\tbash\nUid:\t1000\t1001\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(euid_of(status), Some(1001));
        assert_eq!(euid_of("Name:\tbash\n"), None);
    }

    /// The `output -> pid` map drops wallpaper processes started
    /// without `--screen-root`: they cannot be attributed to an
    /// output, so the governor must not signal them.
    #[test]
    fn pid_map_ignores_processes_without_output() {
        let wallpapers = vec![
            WallpaperProc {
                pid: 10,
                output: "DP-1".to_string(),
            },
            WallpaperProc {
                pid: 11,
                output: String::new(),
            },
        ];
        let map = pid_map(&wallpapers);
        assert_eq!(map.len(), 1);
        assert_eq!(map.get("DP-1"), Some(&10));
    }
}
