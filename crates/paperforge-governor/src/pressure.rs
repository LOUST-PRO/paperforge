//! Host pressure: PSI (pressure stall information) and iGPU state.
//!
//! Both sources are read straight from procfs/sysfs — no subprocess.
//!
//! # Why VRAM, not just "GPU busy %"
//!
//! The DRM buffers of an integrated GPU come out of a fixed carveout
//! (512 MiB on the reference host). At 93 % used, any client asking
//! for a new buffer enters reclaim, blocks in `D`, PSI io rises, and
//! the compositor — on the same GPU — starts processing input late.
//! The desktop shell is the first thing to fall over because it is the
//! one asking for the most buffers.
//!
//! That is why the "extreme load" level looks at VRAM and not only at
//! the busy percentage.

use std::path::Path;

/// Host load snapshot used by the rule table.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HostLoad {
    /// PSI `io` `avg10` in percent (`some`).
    pub psi_io: f64,
    /// PSI `cpu` `avg10` in percent (`some`).
    pub psi_cpu: f64,
    /// PSI `io` `avg10` in percent (`full`).
    pub psi_io_full: f64,
    /// Integrated GPU VRAM used, in percent.
    pub vram_pct: f64,
    /// Integrated GPU busy, in percent.
    pub gpu_busy: f64,
}

/// Read the `avg10` value of a PSI section.
///
/// `kind` is `io`, `cpu`, `memory` or `io`; `section` is `some` or
/// `full`.
pub fn psi_avg10(proc_root: &Path, kind: &str, section: &str) -> Option<f64> {
    let content = std::fs::read_to_string(proc_root.join("pressure").join(kind)).ok()?;
    for line in content.lines() {
        if !line.starts_with(&format!("{section} ")) {
            continue;
        }
        for token in line.split_whitespace() {
            if let Some(value) = token.strip_prefix("avg10=") {
                return value.parse().ok();
            }
        }
    }
    None
}

/// VRAM used (percent) and busy (percent) of the integrated GPU.
///
/// The card is found by looking for a `card*` device whose driver is
/// `amdgpu`; the connector directories (`card0-DP-1`) are skipped.
/// Returns `None` when there is no such device (a discrete GPU only
/// host, or a container without `/sys`).
pub fn igpu_stats(sys_root: &Path) -> Option<(f64, f64)> {
    let drm = sys_root.join("class").join("drm");
    let mut device = None;
    for entry in std::fs::read_dir(&drm).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let candidate = entry.path().join("device");
        let uevent = std::fs::read_to_string(candidate.join("uevent")).unwrap_or_default();
        if uevent.contains("DRIVER=amdgpu") {
            device = Some(candidate);
            break;
        }
    }
    let device = device?;
    let total = read_u64(&device.join("mem_info_vram_total"))?;
    let used = read_u64(&device.join("mem_info_vram_used"))?;
    let busy = read_f64(&device.join("gpu_busy_percent")).unwrap_or(0.0);
    let percent = if total > 0 {
        (used as f64 * 100.0) / (total as f64)
    } else {
        0.0
    };
    Some((percent, busy))
}

fn read_u64(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn read_f64(path: &Path) -> Option<f64> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Read the full host-load snapshot.
pub fn read_host_load(proc_root: &Path, sys_root: &Path) -> HostLoad {
    let (vram_pct, gpu_busy) = igpu_stats(sys_root).unwrap_or((0.0, 0.0));
    HostLoad {
        psi_io: psi_avg10(proc_root, "io", "some").unwrap_or(0.0),
        psi_cpu: psi_avg10(proc_root, "cpu", "some").unwrap_or(0.0),
        psi_io_full: psi_avg10(proc_root, "io", "full").unwrap_or(0.0),
        vram_pct,
        gpu_busy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PSI files are parsed by section, not by position: the `some`
    /// and `full` lines carry different numbers.
    #[test]
    fn psi_sections_are_read_separately() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pressure = dir.path().join("pressure");
        std::fs::create_dir_all(&pressure).expect("mkdir");
        std::fs::write(
            pressure.join("io"),
            "some avg10=25.42 avg60=12.00 avg300=3.11 total=42\nfull avg10=9.11 avg60=4.00 avg300=1.00 total=7\n",
        )
        .expect("write io");
        assert_eq!(psi_avg10(dir.path(), "io", "some"), Some(25.42));
        assert_eq!(psi_avg10(dir.path(), "io", "full"), Some(9.11));
        assert_eq!(psi_avg10(dir.path(), "cpu", "some"), None);
    }

    /// A missing PSI file yields `None`, not a panic.
    #[test]
    fn missing_psi_file_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(psi_avg10(dir.path(), "io", "some"), None);
    }

    /// The iGPU is located by driver, and the connector directories
    /// (`card0-DP-1`) are not mistaken for the card.
    #[test]
    fn igpu_is_found_by_driver() {
        let dir = tempfile::tempdir().expect("tempdir");
        let drm = dir.path().join("class").join("drm");
        let device = drm.join("card0").join("device");
        std::fs::create_dir_all(&device).expect("mkdir");
        std::fs::create_dir_all(drm.join("card0-DP-1")).expect("mkdir connector");
        std::fs::write(device.join("uevent"), "DRIVER=amdgpu\nPCI_ID=1002\n").expect("uevent");
        std::fs::write(device.join("mem_info_vram_total"), "536870912\n").expect("total");
        std::fs::write(device.join("mem_info_vram_used"), "268435456\n").expect("used");
        std::fs::write(device.join("gpu_busy_percent"), "42\n").expect("busy");

        let (vram, busy) = igpu_stats(dir.path()).expect("igpu");
        assert!((vram - 50.0).abs() < 0.01, "vram was {vram}");
        assert!((busy - 42.0).abs() < 0.01, "busy was {busy}");
    }

    /// No integrated GPU (or no `/sys` at all) yields `None` and the
    /// caller substitutes zeroes.
    #[test]
    fn missing_igpu_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(igpu_stats(dir.path()), None);
    }
}
