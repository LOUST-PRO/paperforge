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
//!
//! # Excluded Steam applications
//!
//! The wallpaper engine itself runs under Proton on Steam (app
//! 431960), so its runtime matches the game patterns: the launcher
//! helper carries `Proton - Experimental/proton` and the wineserver
//! carries `/bin/wine`. The governor therefore classified **its own
//! wallpaper** as "a game is running" and paused every background it
//! manages — the governor was stopping itself.
//!
//! The exclusion is by **Steam AppID**: the process whose command
//! line carries `SteamLaunch AppId=<id>` is the root of the
//! application, and every descendant of that root belongs to it. The
//! descendants matter: the wineserver of a Proton application hangs
//! from the launcher and its command line does not mention the AppID
//! at all.
//!
//! The game trigger is global to the scan: a process excluded for one
//! output is excluded for every output.

use std::collections::{HashMap, HashSet, VecDeque};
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

/// Marker that introduces a Steam launch in a command line.
const STEAM_LAUNCH_MARKER: &str = "SteamLaunch";

/// Prefix of the Steam AppID argument of a Steam launch.
const STEAM_APP_ID_PREFIX: &str = "AppId=";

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

/// A process seen in one pass over `/proc`.
struct ProcEntry {
    /// PID of the process.
    pid: i32,
    /// The full command line: the arguments joined by a space, which
    /// is what `pgrep -f` matches against.
    cmdline: String,
    /// `argv[0]`, lossy.
    argv0: String,
    /// Value of `--screen-root`, empty when the flag is absent.
    output: String,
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
///
/// The Steam applications of [`crate::policy::DEFAULT_EXCLUDED_APP_IDS`]
/// (the wallpaper engine itself) do **not** count as games. See
/// [`scan_with_exclusions`].
pub fn scan(proc_root: &Path, want_compile: bool, wallpaper_names: &[&str]) -> ProcSnapshot {
    scan_with_exclusions(
        proc_root,
        want_compile,
        wallpaper_names,
        crate::policy::DEFAULT_EXCLUDED_APP_IDS,
    )
}

/// Scan `proc_root` once, ignoring the processes of the Steam
/// applications listed in `excluded_app_ids`.
///
/// An application is identified by its **Steam AppID**: the process
/// whose command line carries `SteamLaunch AppId=<id>` is the root of
/// the application, and every descendant of that root belongs to it.
/// The descendants matter: the wineserver of a Proton application
/// hangs from the launcher and its command line does not mention the
/// AppID at all.
///
/// The exclusion is **global to the scan**: a process excluded for one
/// output is excluded for every output.
///
/// The scan walks `/proc` in two passes, never recursively: the first
/// reads the command line of every process and finds the roots of the
/// excluded applications, the second reads the parent links and
/// closes the set over their descendants. The second pass is skipped
/// when it cannot change the answer — without a process that matches
/// the game patterns there is nothing to exclude.
pub fn scan_with_exclusions(
    proc_root: &Path,
    want_compile: bool,
    wallpaper_names: &[&str],
    excluded_app_ids: &[u32],
) -> ProcSnapshot {
    let mut snapshot = ProcSnapshot::default();
    let my_euid = current_euid(proc_root);
    let procs = collect_processes(proc_root);

    // The exclusion only matters if some process matches the game
    // patterns: with no candidate the trigger is false whatever the
    // exclusion says, and the parent links are not worth their read.
    let has_game_candidate = procs
        .iter()
        .any(|proc| matches_any(&proc.cmdline, GAME_PATTERNS));
    let excluded = if has_game_candidate {
        excluded_pids(proc_root, &procs, excluded_app_ids)
    } else {
        HashSet::new()
    };

    for proc in &procs {
        // The wallpaper engine is identified by argv[0] only.
        if is_wallpaper_name(&proc.argv0, wallpaper_names) {
            snapshot.wallpapers.push(WallpaperProc {
                pid: proc.pid,
                output: proc.output.clone(),
            });
        }

        // The full command line is the arguments joined by a space —
        // exactly what `pgrep -f` matches against.
        if !snapshot.game_process
            && matches_any(&proc.cmdline, GAME_PATTERNS)
            && !excluded.contains(&proc.pid)
            && same_euid(proc_root, proc.pid, my_euid)
        {
            snapshot.game_process = true;
        }
        if want_compile
            && !snapshot.heavy_compile
            && matches_any(&proc.cmdline, COMPILE_PATTERNS)
            && same_euid(proc_root, proc.pid, my_euid)
        {
            snapshot.heavy_compile = true;
        }
    }
    snapshot
}

/// Read every process of `proc_root` in one pass.
///
/// Each process costs one read of `cmdline`. Kernel threads have no
/// command line and are skipped.
fn collect_processes(proc_root: &Path) -> Vec<ProcEntry> {
    let mut procs = Vec::new();
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return procs;
    };
    let my_pid = std::process::id() as i32;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        if pid == my_pid {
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
        let cmdline = join_args(&args);
        let argv0 = args
            .first()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .unwrap_or_default();
        let output = args
            .iter()
            .position(|a| *a == b"--screen-root")
            .and_then(|i| args.get(i + 1))
            .map(|v| String::from_utf8_lossy(v).into_owned())
            .unwrap_or_default();
        procs.push(ProcEntry {
            pid,
            cmdline,
            argv0,
            output,
        });
    }
    procs
}

/// The PIDs of the processes that belong to an excluded application.
///
/// Two passes: the first finds the roots (the command lines that carry
/// an excluded AppID), the second reads the parent links of the
/// processes and closes the set over the descendants of the roots.
fn excluded_pids(proc_root: &Path, procs: &[ProcEntry], excluded_app_ids: &[u32]) -> HashSet<i32> {
    let mut excluded = HashSet::new();
    if excluded_app_ids.is_empty() {
        return excluded;
    }

    // Pass 1: the roots.
    let mut roots = Vec::new();
    for proc in procs {
        if let Some(app_id) = steam_app_id(&proc.cmdline) {
            if excluded_app_ids.contains(&app_id) {
                roots.push(proc.pid);
            }
        }
    }
    if roots.is_empty() {
        return excluded;
    }

    // The children of every process, so the closure can walk down.
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for proc in procs {
        let ppid = ppid_of(proc_root, proc.pid).unwrap_or(0);
        if ppid > 0 {
            children.entry(ppid).or_default().push(proc.pid);
        }
    }

    // Pass 2: the closure over the descendants.
    let mut queue: VecDeque<i32> = VecDeque::new();
    for root in roots {
        if excluded.insert(root) {
            queue.push_back(root);
        }
    }
    while let Some(pid) = queue.pop_front() {
        let Some(kids) = children.get(&pid) else {
            continue;
        };
        for kid in kids {
            if excluded.insert(*kid) {
                queue.push_back(*kid);
            }
        }
    }
    excluded
}

/// The Steam AppID carried by a command line, if any.
///
/// Steam launches an application through its helper: `reaper
/// SteamLaunch AppId=431960 -- ...`. The AppID is the identity of
/// the application.
pub fn steam_app_id(cmdline: &str) -> Option<u32> {
    let mut after_launch = false;
    for token in cmdline.split_whitespace() {
        if token == STEAM_LAUNCH_MARKER {
            after_launch = true;
            continue;
        }
        if after_launch {
            if let Some(raw) = token.strip_prefix(STEAM_APP_ID_PREFIX) {
                if let Ok(app_id) = raw.parse::<u32>() {
                    return Some(app_id);
                }
            }
        }
    }
    None
}

/// Parent PID of a process, from `/proc/<pid>/stat` (field 4).
fn ppid_of(proc_root: &Path, pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    ppid_of_stat(&stat)
}

/// Parse the parent PID out of a `/proc/<pid>/stat` body.
///
/// The fields are `pid (comm) state ppid ...`. The command name is
/// parenthesised and may itself contain spaces and parentheses, so
/// the parse starts after the **last** `)`.
pub fn ppid_of_stat(stat: &str) -> Option<i32> {
    let tail = stat.rfind(')')? + 1;
    let mut fields = stat.get(tail..)?.split_whitespace();
    let _state = fields.next()?; // field 3: the process state
    fields.next()?.parse().ok() // field 4: the parent PID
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
    is_wallpaper_name(&String::from_utf8_lossy(argv0), names)
}

/// Is `argv0` the wallpaper engine? (the string form of
/// [`is_wallpaper_argv0`])
fn is_wallpaper_name(argv0: &str, names: &[&str]) -> bool {
    let base = argv0.rsplit('/').next().unwrap_or(argv0);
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
        let flat: Vec<(i32, i32, &[&str], u32)> = entries
            .iter()
            .map(|(pid, args, uid)| (*pid, 0, *args, *uid))
            .collect();
        fake_proc_tree(&flat)
    }

    /// Build a fake `/proc` tree with **parent PIDs**, so the
    /// propagation of an exclusion to the descendants of a process can
    /// be exercised.
    ///
    /// Each pid gets a `cmdline` (NUL separated), a `stat` (the parent
    /// PID) and a `status` (the UID).
    fn fake_proc_tree(entries: &[(i32, i32, &[&str], u32)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        for (pid, ppid, args, uid) in entries {
            let proc_dir = root.join(pid.to_string());
            std::fs::create_dir_all(&proc_dir).expect("mkdir");
            let mut cmdline = Vec::new();
            for arg in *args {
                cmdline.extend_from_slice(arg.as_bytes());
                cmdline.push(0);
            }
            std::fs::write(proc_dir.join("cmdline"), cmdline).expect("write cmdline");
            std::fs::write(
                proc_dir.join("stat"),
                format!("{pid} (test) S {ppid} 0 0 0 -1 0\n"),
            )
            .expect("write stat");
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

    /// The Steam launcher helper of the wallpaper engine, as it was
    /// measured on the reference host (pid 626681): the command line
    /// carries the AppID **and** matches the `proton ` pattern.
    const WALLPAPER_ROOT: &[&str] = &[
        "/home/lou/.local/share/Steam/steamrt64/reaper",
        "SteamLaunch",
        "AppId=431960",
        "--",
        "/home/lou/.local/share/Steam/steamapps/common/Proton - Experimental/proton",
        "waitforexitandrun",
    ];

    /// The wineserver of a Proton application (pid 629537): it hangs
    /// from the launcher and its command line matches `/bin/wine`, but
    /// it does **not** mention the AppID.
    const WINESERVER: &[&str] = &[
        "/home/lou/.local/share/Steam/steamapps/common/Proton - Experimental/files/lib/wine/../../bin/wineserver",
    ];

    /// A launcher whose command line matches **no** game pattern, so a
    /// test can tell "the root was detected" from "the descendant was
    /// detected".
    const PLAIN_ROOT: &[&str] = &[
        "/home/lou/.local/share/Steam/steamrt64/reaper",
        "SteamLaunch",
        "AppId=431960",
        "--",
        "/usr/bin/some-helper",
    ];

    /// The AppID is read from the Steam launch marker.
    #[test]
    fn steam_app_id_is_read_from_the_launch_marker() {
        assert_eq!(
            steam_app_id("reaper SteamLaunch AppId=431960 -- /usr/bin/foo"),
            Some(431960)
        );
        assert_eq!(
            steam_app_id("reaper SteamLaunch -- AppId=1091500"),
            Some(1091500)
        );
        assert_eq!(steam_app_id("/usr/bin/cargo build"), None);
        assert_eq!(steam_app_id("SteamLaunch AppId=not-a-number"), None);
    }

    /// The parent PID is field 4 of `/proc/<pid>/stat`, after the
    /// command name — which may itself contain spaces and
    /// parentheses.
    #[test]
    fn ppid_is_read_from_the_stat_body() {
        assert_eq!(
            ppid_of_stat("626681 (reaper SteamLaunch) S 628357 0 0 0"),
            Some(628357)
        );
        assert_eq!(ppid_of_stat("1 (init) S 0 0 0 0"), Some(0));
        assert_eq!(ppid_of_stat("garbage"), None);
    }

    /// The governor must not classify **its own wallpaper** as a
    /// game: the wallpaper engine runs under Proton on Steam (app
    /// 431960) and its wineserver hangs from the launcher without
    /// carrying the AppID. Without the exclusion the governor set
    /// `game_process` on every poll and paused every background it
    /// manages — it stopped itself.
    #[test]
    fn the_wallpaper_engine_is_not_a_game() {
        let (_guard, root) = fake_proc_tree(&[
            (626681, 1, WALLPAPER_ROOT, 1000),
            (629537, 626681, WINESERVER, 1000),
        ]);
        let snap = scan_with_exclusions(&root, false, &["linux-wallpaperengine"], &[431960]);
        assert!(!snap.game_process);
    }

    /// The default scan carries the default exclusion list, so the
    /// daemon does not need an environment variable to stop pausing
    /// its own wallpaper.
    #[test]
    fn the_default_scan_excludes_the_wallpaper_engine() {
        let (_guard, root) = fake_proc_tree(&[
            (626681, 1, WALLPAPER_ROOT, 1000),
            (629537, 626681, WINESERVER, 1000),
        ]);
        assert!(!scan(&root, false, &["linux-wallpaperengine"]).game_process);
    }

    /// A **real** game is still a game. The exclusion is by AppID,
    /// not a blanket "Proton is not a game": another Steam
    /// application keeps the trigger, through the very same
    /// wineserver.
    #[test]
    fn another_steam_app_is_still_a_game() {
        let (_guard, root) = fake_proc_tree(&[
            (
                100,
                1,
                &[
                    "/home/lou/.local/share/Steam/steamrt64/reaper",
                    "SteamLaunch",
                    "AppId=1091500",
                    "--",
                    "/games/game/bin/game.exe",
                ],
                1000,
            ),
            (200, 100, WINESERVER, 1000),
        ]);
        let snap = scan_with_exclusions(&root, false, &["linux-wallpaperengine"], &[431960]);
        assert!(snap.game_process);
    }

    /// The excluded list is a parameter: pointing it at another AppID
    /// stops excluding the wallpaper engine, and the wineserver is
    /// detected again.
    #[test]
    fn the_excluded_app_id_list_is_configurable() {
        let (_guard, root) = fake_proc_tree(&[
            (626681, 1, PLAIN_ROOT, 1000),
            (629537, 626681, WINESERVER, 1000),
        ]);
        // 431960 is not in the list any more.
        let snap = scan_with_exclusions(&root, false, &["linux-wallpaperengine"], &[999999]);
        assert!(snap.game_process);
        // ... and it is in this one.
        let snap =
            scan_with_exclusions(&root, false, &["linux-wallpaperengine"], &[999999, 431960]);
        assert!(!snap.game_process);
    }

    /// An empty exclusion list excludes nothing: the wallpaper
    /// engine is then a game like any other.
    #[test]
    fn an_empty_exclusion_list_excludes_nothing() {
        let (_guard, root) = fake_proc_tree(&[(626681, 1, WALLPAPER_ROOT, 1000)]);
        let snap = scan_with_exclusions(&root, false, &["linux-wallpaperengine"], &[]);
        assert!(snap.game_process);
    }
}
