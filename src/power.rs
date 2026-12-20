//! Idle power, from RAPL (whole SoC / CPU package) and the battery gauge.
//!
//! On Linux, RAPL energy counters are root-only on most distros, so reading
//! them falls back to `sudo -n cat`: passwordless sudo is a no-op prompt-wise,
//! and without it the power columns simply come out empty instead of wrong.
//! Set `WG_BENCH_NO_SUDO=1` to keep the tool from escalating at all.
//!
//! FreeBSD exposes no RAPL interface, so `psys`/`pkg` are always unavailable
//! (`None`); battery draw comes from the ACPI `hw.acpi.battery.*` sysctls when a
//! real battery is present and discharging.

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::Command;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::time::Instant;

#[derive(Clone, Copy, Debug)]
pub struct Reading {
    /// energy counter, microjoules
    uj: u64,
    /// wrap-around width of that counter
    max: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    /// psys: CPU + iGPU + fabric, the best proxy for battery drain
    pub psys: Option<Reading>,
    /// package-0: CPU package only
    pub pkg: Option<Reading>,
    /// when the counters were read, used instead of the requested phase length
    pub at: Instant,
}

impl Default for Sample {
    fn default() -> Self {
        Self {
            psys: None,
            pkg: None,
            at: Instant::now(),
        }
    }
}

/// One reading of both RAPL domains. Cheap enough to call twice per phase.
///
/// The timestamp is taken *after* the reads: a `sudo -n cat` fork can take tens
/// of milliseconds, and dividing by a window that ends before that work biases
/// the reported watts high.
#[cfg(target_os = "linux")]
pub fn sample() -> Sample {
    let (psys, pkg) = domains();
    let psys = psys.as_ref().and_then(|d| d.read());
    let pkg = pkg.as_ref().and_then(|d| d.read());
    Sample {
        at: Instant::now(),
        psys,
        pkg,
    }
}

/// FreeBSD exposes no RAPL powercap interface: both domains are reported as
/// unavailable (`None`), never as zero watts.
#[cfg(target_os = "freebsd")]
pub fn sample() -> Sample {
    Sample {
        at: Instant::now(),
        psys: None,
        pkg: None,
    }
}

/// Watts between two samples, or `None` when either side is missing or the
/// actual measured window is too short to mean anything. The requested CLI
/// duration is not used: sleeps and GTK's main loop both overshoot.
pub fn delta(a: Sample, b: Sample) -> (Option<f64>, Option<f64>) {
    let seconds = b.at.saturating_duration_since(a.at).as_secs_f64();
    if seconds < 0.5 {
        return (None, None);
    }
    let watts = |a: Option<Reading>, b: Option<Reading>| {
        let (a, b) = (a?, b?);
        let d = if b.uj >= a.uj {
            b.uj - a.uj
        } else {
            // saturating: a corrupt `max` must not panic in debug builds or
            // silently wrap into a plausible-looking watt value
            b.max.saturating_sub(a.uj).saturating_add(b.uj)
        };
        Some(d as f64 / 1e6 / seconds)
    };
    (watts(a.psys, b.psys), watts(a.pkg, b.pkg))
}

#[cfg(target_os = "linux")]
struct Domain {
    energy: PathBuf,
    max: u64,
}

#[cfg(target_os = "linux")]
impl Domain {
    fn read(&self) -> Option<Reading> {
        let uj = read_u64(&self.energy)?;
        Some(Reading { uj, max: self.max })
    }
}

#[cfg(target_os = "linux")]
fn read_u64(path: &Path) -> Option<u64> {
    if let Ok(s) = fs::read_to_string(path) {
        return s.trim().parse().ok();
    }
    if crate::cli::env_flag("WG_BENCH_NO_SUDO") {
        return None;
    }
    // root-only: energy_uj, and the cgroup files the script used to touch
    let out = Command::new("sudo")
        .args(["-n", "cat"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()?.trim().parse().ok()
}

/// The psys and package-0 domains, found by name rather than by index: the
/// numbering differs between platforms. Cached: the powercap tree does not
/// change while the tool runs, and every sample used to re-read it.
#[cfg(target_os = "linux")]
fn domains() -> &'static (Option<Domain>, Option<Domain>) {
    static DOMAINS: OnceLock<(Option<Domain>, Option<Domain>)> = OnceLock::new();
    DOMAINS.get_or_init(|| {
        let mut psys = None;
        let mut pkg = None;
        let Ok(rd) = fs::read_dir("/sys/class/powercap") else {
            return (None, None);
        };
        for entry in rd.flatten() {
            let dir = entry.path();
            let Ok(name) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            let name = name.trim();
            let Some(max) = fs::read_to_string(dir.join("max_energy_range_uj"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
            else {
                continue;
            };
            let domain = Domain {
                energy: dir.join("energy_uj"),
                max,
            };
            match name {
                "psys" => psys = Some(domain),
                "package-0" => pkg = Some(domain),
                _ => {}
            }
        }
        (psys, pkg)
    })
}

/// The battery to report, with its status string.
///
/// `readdir` order is arbitrary. Prefer `BAT0`, then a gauge that actually has
/// `power_now`, then the lowest name, so two machines with different enumera-
/// order do not report different batteries.
#[cfg(target_os = "linux")]
pub fn battery() -> Option<(PathBuf, String)> {
    let mut batteries: Vec<(String, PathBuf)> = fs::read_dir("/sys/class/power_supply")
        .ok()?
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .filter(|(name, _)| name.starts_with("BAT"))
        .collect();
    batteries.sort_by(|a, b| {
        let key = |item: &(String, PathBuf)| {
            (
                item.0 != "BAT0",
                !item.1.join("power_now").exists(),
                item.0.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    let (_, dir) = batteries.into_iter().next()?;
    let status = fs::read_to_string(dir.join("status"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into());
    Some((dir, status))
}

/// Decode `hw.acpi.battery.state` bits. `ACPI_BATT_STAT_NOT_PRESENT` is the
/// invalid+critical mask (0x7); a critically low battery that is still
/// discharging (0x5) remains a real discharging battery.
#[cfg(target_os = "freebsd")]
fn acpi_battery_status(state: i64) -> Option<&'static str> {
    if state < 0 || (state & 3) == 3 || state == 4 {
        return None;
    }
    Some(if state & 1 != 0 {
        "Discharging"
    } else if state & 2 != 0 {
        "Charging"
    } else {
        "Full"
    })
}

#[cfg(target_os = "freebsd")]
pub fn battery() -> Option<(PathBuf, String)> {
    if crate::proc::sysctl_u64("hw.acpi.battery.units").unwrap_or(0) == 0 {
        return None;
    }
    let state = crate::proc::sysctl_i64("hw.acpi.battery.state")?;
    let life = crate::proc::sysctl_i64("hw.acpi.battery.life").unwrap_or(-1);
    if life < 0 {
        return None;
    }
    let status = acpi_battery_status(state)?;
    Some((PathBuf::from("/dev/acpi"), status.to_string()))
}

/// Whether the two RAPL domains can be read at all, for `--check`.
///
/// Cached per domain: the answer cannot change while the process runs, and on a
/// root-only machine every call used to fork `sudo` twice.
#[cfg(target_os = "linux")]
pub fn readable() -> (bool, bool) {
    static PSYS: OnceLock<bool> = OnceLock::new();
    static PKG: OnceLock<bool> = OnceLock::new();
    let (psys, pkg) = domains();
    (
        *PSYS.get_or_init(|| psys.as_ref().and_then(|d| d.read()).is_some()),
        *PKG.get_or_init(|| pkg.as_ref().and_then(|d| d.read()).is_some()),
    )
}

/// FreeBSD has no RAPL powercap domains.
#[cfg(target_os = "freebsd")]
pub fn readable() -> (bool, bool) {
    (false, false)
}

/// Battery draw in watts. `power_now` is only meaningful while discharging:
/// many embedded controllers report charge power when plugged in.
#[cfg(target_os = "linux")]
pub fn battery_watts() -> Option<f64> {
    let (dir, status) = battery()?;
    if status != "Discharging" {
        return None;
    }
    let uw: f64 = fs::read_to_string(dir.join("power_now"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(uw / 1e6)
}

/// FreeBSD ACPI battery rate is reported in mW, and only while discharging.
#[cfg(target_os = "freebsd")]
pub fn battery_watts() -> Option<f64> {
    let (_, status) = battery()?;
    if status != "Discharging" {
        return None;
    }
    let mw = crate::proc::sysctl_i64("hw.acpi.battery.rate")?;
    (mw > 0).then(|| mw as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn reading(uj: u64, max: u64) -> Reading {
        Reading { uj, max }
    }

    #[test]
    fn watts_use_the_measured_interval_not_the_requested_one() {
        let t0 = Instant::now();
        let a = Sample {
            psys: Some(reading(1_000_000, u64::MAX)),
            pkg: Some(reading(500_000, u64::MAX)),
            at: t0,
        };
        let b = Sample {
            psys: Some(reading(3_000_000, u64::MAX)),
            pkg: Some(reading(1_500_000, u64::MAX)),
            at: t0 + Duration::from_secs(2),
        };
        // 2 J over 2 s = 1 W; 1 J over 2 s = 0.5 W
        let (psys, pkg) = delta(a, b);
        assert_eq!(psys, Some(1.0));
        assert_eq!(pkg, Some(0.5));
    }

    #[test]
    fn a_window_shorter_than_half_a_second_is_not_a_measurement() {
        let t0 = Instant::now();
        let a = Sample {
            psys: Some(reading(0, u64::MAX)),
            at: t0,
            ..Default::default()
        };
        let b = Sample {
            psys: Some(reading(1_000_000, u64::MAX)),
            at: t0 + Duration::from_millis(400),
            ..Default::default()
        };
        assert_eq!(delta(a, b), (None, None));
    }

    #[test]
    fn a_counter_wrap_uses_the_domain_width_without_overflowing() {
        let t0 = Instant::now();
        let max = 1_000_000;
        let a = Sample {
            psys: Some(reading(900_000, max)),
            at: t0,
            ..Default::default()
        };
        let b = Sample {
            psys: Some(reading(100_000, max)),
            at: t0 + Duration::from_secs(1),
            ..Default::default()
        };
        // (max - 900k) + 100k = 200k uJ over 1 s = 0.2 W
        assert_eq!(delta(a, b).0, Some(0.2));

        // a corrupt width must saturate instead of panicking or wrapping
        let bad = Sample {
            psys: Some(reading(1, u64::MAX)),
            at: t0 + Duration::from_secs(1),
            ..Default::default()
        };
        assert!(delta(a, bad).0.is_some());
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn rapl_is_unavailable_not_zero_on_freebsd() {
        assert_eq!(readable(), (false, false));
        let s = sample();
        assert!(s.psys.is_none());
        assert!(s.pkg.is_none());
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn acpi_battery_states_decode_and_not_present_is_none() {
        assert_eq!(acpi_battery_status(7), None);
        assert_eq!(acpi_battery_status(3), None);
        assert_eq!(acpi_battery_status(-1), None);
        assert_eq!(acpi_battery_status(1), Some("Discharging"));
        assert_eq!(acpi_battery_status(5), Some("Discharging"));
        assert_eq!(acpi_battery_status(2), Some("Charging"));
        assert_eq!(acpi_battery_status(0), Some("Full"));
    }
}
