//! Hardware, display and session identity: the context that decides whether two
//! runs may be compared at all. Measured quantities live in `proc` and `power`.

use std::collections::HashMap;
use std::fs;
use std::sync::OnceLock;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::proc;

/// A process holding this much PSS makes a run incomparable: it competes for
/// RAM and, usually, CPU. One constant so `--check`, the run and `--report`
/// cannot disagree about what "clean" means.
pub const CONTAMINANT_MIB: f64 = 150.0;

pub fn read(path: &str) -> Option<String> {
    proc::read(path)
}

// ------------------------------------------------------------- snapshots ---

#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Linux: `memory.current`, the whole cgroup with page cache included.
    /// FreeBSD: the login session's resident set (`ki_rssize` sum), which is
    /// the authoritative session total.
    pub total_mib: f64,
    /// Linux: `memory.stat` categories. FreeBSD: approximate shares of the
    /// session RSS derived from vmmap resident-page proportions; `kernel_mib`
    /// is not measured on FreeBSD and is reported as null.
    pub anon_mib: f64,
    pub shmem_mib: f64,
    pub file_mib: f64,
    pub kernel_mib: f64,
    /// Linux: per-cgroup swap. FreeBSD: system-wide used swap (there is no
    /// per-session swap accounting).
    pub swap_mib: f64,
    pub cpu_usec: u64,
    pub comp_ns: u64,
    /// compositor threads with their CPU time in nanoseconds, at sample time
    pub comp_tasks: Vec<proc::Task>,
    pub comp_wakeups: u64,
    pub procs: usize,
    pub comp_pss_mib: f64,
    /// (pid, comm, CPU ns) for the session at the same instant as `cpu_usec`
    pub cpu_procs: Vec<(u32, String, u64)>,
    /// when the counters above were read; the wall-clock window is derived from
    /// this, never from the requested CLI duration
    pub at: Instant,
}

impl Snapshot {
    /// What the session actually holds in memory.
    ///
    /// Linux: `anon + shmem`, excluding page cache, which follows whatever the
    /// session read rather than what the desktop costs. FreeBSD: the session's
    /// resident set, the same value the 25 ms peak sampler reads, because
    /// vmmap cannot split it into an exact partition.
    #[cfg(target_os = "linux")]
    pub fn working_set_mib(&self) -> f64 {
        self.anon_mib + self.shmem_mib
    }

    #[cfg(target_os = "freebsd")]
    pub fn working_set_mib(&self) -> f64 {
        self.total_mib
    }

    /// Fill fields that `take_light` intentionally skips on platforms where
    /// they cost a vmmap walk or a helper process. Linux's light snapshot
    /// already has all of them.
    #[cfg(target_os = "linux")]
    fn fill_memory_detail(&mut self) {}

    #[cfg(target_os = "freebsd")]
    fn fill_memory_detail(&mut self) {
        // Scale vmmap shares to this snapshot's already measured total, not a
        // fresh RSS sample, so the breakdown always sums to `total_mib`.
        let m = proc::session_mem_stat_for_total(self.total_mib);
        self.anon_mib = m.anon;
        self.shmem_mib = m.shmem;
        self.file_mib = m.file;
        self.kernel_mib = m.kernel;
        self.swap_mib = proc::session_swap_current_mib();
    }

    /// One-shot snapshot for callers that only need a value at one instant.
    /// It uses the start ordering, so the expensive scans are outside the
    /// interval a subsequent snapshot will measure.
    pub fn take(comp_pid: Option<u32>) -> Self {
        Self::begin(comp_pid)
    }

    /// Start of a measured window: scan first, then read the counters, then
    /// timestamp. The scan is therefore *before* the window, not inside it.
    pub fn begin(comp_pid: Option<u32>) -> Self {
        let mut snap = Self::take_light();
        snap.fill_memory_detail();
        snap.procs = proc::session_pids().len();
        snap.comp_pss_mib = comp_pid
            .map(|p| proc::pss_tree(p).0 as f64 / 1024.0)
            .unwrap_or(0.0);
        snap.cpu_procs = proc::cpu_procs();
        snap.comp_tasks = comp_pid.map(proc::tasks).unwrap_or_default();
        snap.comp_ns = comp_pid
            .map(|p| proc::process_cpu_ns(p, &snap.comp_tasks))
            .unwrap_or(0);
        snap.comp_wakeups = comp_pid.map(proc::process_wakeups).unwrap_or(0);
        // Counters last: everything above is the benchmark's own work and is
        // deliberately excluded from the interval.
        snap.cpu_usec = proc::session_cpu_usec();
        snap.at = Instant::now();
        snap
    }

    /// End of a measured window: read the counters first, then scan, then keep
    /// the timestamp taken before the scan. The scan is *after* the window.
    pub fn end(comp_pid: Option<u32>) -> Self {
        let cpu_usec = proc::session_cpu_usec();
        let at = Instant::now();
        let mut snap = Self::take_light();
        snap.fill_memory_detail();
        snap.cpu_usec = cpu_usec;
        snap.at = at;
        snap.cpu_procs = proc::cpu_procs();
        snap.comp_tasks = comp_pid.map(proc::tasks).unwrap_or_default();
        snap.comp_ns = comp_pid
            .map(|p| proc::process_cpu_ns(p, &snap.comp_tasks))
            .unwrap_or(0);
        snap.comp_wakeups = comp_pid.map(proc::process_wakeups).unwrap_or(0);
        snap.procs = proc::session_pids().len();
        snap.comp_pss_mib = comp_pid
            .map(|p| proc::pss_tree(p).0 as f64 / 1024.0)
            .unwrap_or(0.0);
        snap
    }

    /// The cheap counters the 1 s live labels need, without the process and
    /// mapping walks that make a full snapshot expensive.
    ///
    /// Linux reads the cgroup files. FreeBSD reads the login session's RSS and
    /// CPU from `KERN_PROC_SESSION` and leaves the vmmap breakdown, system
    /// swap and process scans to full snapshots.
    #[cfg(target_os = "linux")]
    pub fn take_light() -> Self {
        let m = proc::session_mem_stat();
        Self {
            total_mib: proc::session_memory_current_mib(),
            anon_mib: m.anon,
            shmem_mib: m.shmem,
            file_mib: m.file,
            kernel_mib: m.kernel,
            swap_mib: proc::session_swap_current_mib(),
            cpu_usec: proc::session_cpu_usec(),
            comp_ns: 0,
            comp_tasks: Vec::new(),
            comp_wakeups: 0,
            procs: 0,
            comp_pss_mib: 0.0,
            cpu_procs: Vec::new(),
            at: Instant::now(),
        }
    }

    #[cfg(target_os = "freebsd")]
    pub fn take_light() -> Self {
        Self {
            total_mib: proc::session_memory_current_mib(),
            anon_mib: 0.0,
            shmem_mib: 0.0,
            file_mib: 0.0,
            kernel_mib: 0.0,
            swap_mib: 0.0,
            cpu_usec: proc::session_cpu_usec(),
            comp_ns: 0,
            comp_tasks: Vec::new(),
            comp_wakeups: 0,
            procs: 0,
            comp_pss_mib: 0.0,
            cpu_procs: Vec::new(),
            at: Instant::now(),
        }
    }

    /// Same session total and per-process baseline as this snapshot, for
    /// attribution over exactly this window rather than a nearby settle phase.
    pub fn cpu_snapshot(&self) -> proc::CpuSnapshot {
        proc::CpuSnapshot {
            total_usec: self.cpu_usec,
            procs: self.cpu_procs.clone(),
        }
    }

    /// (session CPU % of one core, compositor CPU % of one core)
    pub fn delta_cpu(&self, after: &Snapshot, seconds: f64) -> (f64, f64) {
        if seconds <= 0.0 {
            return (0.0, 0.0);
        }
        let cpu = after.cpu_usec.saturating_sub(self.cpu_usec) as f64 / 1e6 / seconds * 100.0;
        let comp = after.comp_ns.saturating_sub(self.comp_ns) as f64 / 1e9 / seconds * 100.0;
        (cpu, comp)
    }
}

/// Processes big enough to make a run incomparable, excluding the compositor and
/// the benchmark itself.
pub fn contaminants(exclude: &[u32]) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    for pid in proc::session_pids() {
        if exclude.contains(&pid) {
            continue;
        }
        let mib = proc::pss_kb(pid) as f64 / 1024.0;
        if mib >= CONTAMINANT_MIB {
            out.push((proc::comm(pid).unwrap_or_else(|| format!("pid {pid}")), mib));
        }
    }
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out
}

// --------------------------------------------------------------- display ---

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Display {
    pub connector: String,
    /// preferred (physical) mode from DRM
    pub mode: String,
    /// refresh derived from the EDID detailed timing, independent of the compositor
    pub refresh_hz: Option<f64>,
    /// what the compositor says it is presenting at
    pub compositor_hz: Option<f64>,
    pub logical_w: u32,
    pub logical_h: u32,
    pub scale: f64,
    pub outputs: usize,
    pub brightness: Option<u64>,
    pub brightness_max: Option<u64>,
}

pub struct DisplayHint {
    pub logical_w: u32,
    pub logical_h: u32,
    pub scale: f64,
    pub compositor_hz: Option<f64>,
}

impl Default for DisplayHint {
    fn default() -> Self {
        Self {
            logical_w: 0,
            logical_h: 0,
            scale: 0.0,
            compositor_hz: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Output {
    pub connector: String,
    pub connected: bool,
    pub mode: Option<String>,
}

#[cfg(target_os = "linux")]
pub fn outputs() -> Vec<Output> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/class/drm") else {
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.contains('-') {
            continue;
        }
        let base = e.path();
        let connected =
            proc::read(&base.join("status").to_string_lossy()) == Some("connected".into());
        let mode = proc::read(&base.join("modes").to_string_lossy())
            .and_then(|m| m.lines().next().map(str::to_string));
        out.push(Output {
            connector: name,
            connected,
            mode,
        });
    }
    out.sort_by(|a, b| a.connector.cmp(&b.connector));
    out
}

/// Refresh of a connector's preferred mode, computed from the first detailed
/// timing descriptor in the EDID. Independent of what the compositor claims.
fn edid_refresh_from_bytes(b: &[u8]) -> Option<f64> {
    const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if b.len() < 72 || b[..8] != HEADER {
        return None;
    }
    let d = &b[54..72];
    let pixclk = u16::from_le_bytes([d[0], d[1]]) as f64 * 10_000.0;
    if pixclk <= 0.0 {
        return None;
    }
    let hact = d[2] as f64 + (d[4] & 0xf0) as f64 * 16.0;
    let hblank = d[3] as f64 + (d[4] & 0x0f) as f64 * 256.0;
    let vact = d[5] as f64 + (d[7] & 0xf0) as f64 * 16.0;
    let vblank = d[6] as f64 + (d[7] & 0x0f) as f64 * 256.0;
    if hact + hblank <= 0.0 || vact + vblank <= 0.0 {
        return None;
    }
    Some(pixclk / (hact + hblank) / (vact + vblank))
}

#[cfg(target_os = "linux")]
fn edid_refresh(connector: &str) -> Option<f64> {
    let b = fs::read(format!("/sys/class/drm/{connector}/edid")).ok()?;
    edid_refresh_from_bytes(&b)
}

pub fn display(hint: DisplayHint) -> Display {
    let (outs, refresh_hz) = display_probe();
    let connected: Vec<&Output> = outs.iter().filter(|o| o.connected).collect();
    let first = connected.first();
    let backlight = backlight();
    Display {
        connector: first.map(|o| o.connector.clone()).unwrap_or_default(),
        mode: first.and_then(|o| o.mode.clone()).unwrap_or_default(),
        refresh_hz,
        compositor_hz: hint.compositor_hz,
        logical_w: hint.logical_w,
        logical_h: hint.logical_h,
        scale: hint.scale,
        outputs: connected.len(),
        brightness: backlight.as_ref().map(|b| b.value),
        brightness_max: backlight.as_ref().map(|b| b.max),
    }
}

pub struct Backlight {
    pub name: String,
    pub value: u64,
    pub max: u64,
}

#[cfg(target_os = "linux")]
pub fn backlight() -> Option<Backlight> {
    let mut entries: Vec<(String, std::path::PathBuf)> = fs::read_dir("/sys/class/backlight")
        .ok()?
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .collect();
    // readdir order is arbitrary: a keyboard backlight can sort first. Prefer a
    // real panel, then any non-keyboard device, then a stable name.
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let chosen = entries
        .iter()
        .find(|(name, dir)| {
            !name.contains("kbd")
                && proc::read(&dir.join("type").to_string_lossy()).as_deref() == Some("panel")
        })
        .or_else(|| entries.iter().find(|(name, _)| !name.contains("kbd")))
        .cloned()
        .or_else(|| entries.into_iter().next())?;
    let (name, dir) = chosen;
    let value = proc::read_u64(&dir.join("brightness").to_string_lossy())?;
    let max = proc::read_u64(&dir.join("max_brightness").to_string_lossy()).unwrap_or(0);
    Some(Backlight { name, value, max })
}

#[cfg(target_os = "freebsd")]
mod freebsd_display {
    use super::*;
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::os::unix::io::AsRawFd;

    #[repr(C)]
    struct DrmModeRes {
        count_fbs: c_int,
        fbs: *mut u32,
        count_crtcs: c_int,
        crtcs: *mut u32,
        count_connectors: c_int,
        connectors: *mut u32,
        count_encoders: c_int,
        encoders: *mut u32,
        min_width: u32,
        max_width: u32,
        min_height: u32,
        max_height: u32,
    }

    #[repr(C)]
    struct DrmModeInfo {
        clock: u32,
        hdisplay: u16,
        hsync_start: u16,
        hsync_end: u16,
        htotal: u16,
        hskew: u16,
        vdisplay: u16,
        vsync_start: u16,
        vsync_end: u16,
        vtotal: u16,
        vscan: u16,
        vrefresh: u32,
        flags: u32,
        kind: u32,
        name: [c_char; 32],
    }

    #[repr(C)]
    struct DrmModeConnector {
        connector_id: u32,
        encoder_id: u32,
        connector_type: u32,
        connector_type_id: u32,
        connection: c_int,
        mm_width: u32,
        mm_height: u32,
        subpixel: c_int,
        count_modes: c_int,
        modes: *mut DrmModeInfo,
        count_props: c_int,
        props: *mut u32,
        prop_values: *mut u64,
        count_encoders: c_int,
        encoders: *mut u32,
    }

    #[repr(C)]
    struct DrmModeProperty {
        prop_id: u32,
        flags: u32,
        name: [c_char; 32],
        count_values: c_int,
        values: *mut u64,
        count_enums: c_int,
        enums: *mut c_void,
        count_blobs: c_int,
        blob_ids: *mut u32,
    }

    #[repr(C)]
    struct DrmModePropertyBlob {
        id: u32,
        length: u32,
        data: *mut c_void,
    }

    unsafe extern "C" {
        fn drmModeGetResources(fd: c_int) -> *mut DrmModeRes;
        fn drmModeFreeResources(ptr: *mut DrmModeRes);
        fn drmModeGetConnector(fd: c_int, connector_id: u32) -> *mut DrmModeConnector;
        fn drmModeFreeConnector(ptr: *mut DrmModeConnector);
        fn drmModeGetProperty(fd: c_int, property_id: u32) -> *mut DrmModeProperty;
        fn drmModeFreeProperty(ptr: *mut DrmModeProperty);
        fn drmModeGetPropertyBlob(fd: c_int, blob_id: u32) -> *mut DrmModePropertyBlob;
        fn drmModeFreePropertyBlob(ptr: *mut DrmModePropertyBlob);
        fn drmModeGetConnectorTypeName(connector_type: u32) -> *const c_char;
    }

    pub(super) struct Connector {
        pub name: String,
        pub connected: bool,
        pub mode: Option<String>,
        pub edid: Option<Vec<u8>>,
    }

    pub(super) fn card_nodes() -> Vec<String> {
        let mut nodes = Vec::new();
        let Ok(rd) = fs::read_dir("/dev/dri") else {
            return nodes;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(num) = name.strip_prefix("card") else {
                continue;
            };
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                nodes.push(name);
            }
        }
        nodes.sort_by_key(|n| {
            n.strip_prefix("card")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(u32::MAX)
        });
        nodes
    }

    fn type_name(kind: u32) -> String {
        unsafe {
            let p = drmModeGetConnectorTypeName(kind);
            if p.is_null() {
                kind.to_string()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    fn edid_of(fd: c_int, conn: &DrmModeConnector) -> Option<Vec<u8>> {
        if conn.count_props <= 0 || conn.props.is_null() || conn.prop_values.is_null() {
            return None;
        }
        for i in 0..conn.count_props as usize {
            unsafe {
                let prop_id = *conn.props.add(i);
                let prop = drmModeGetProperty(fd, prop_id);
                if prop.is_null() {
                    continue;
                }
                let name = CStr::from_ptr((*prop).name.as_ptr()).to_string_lossy();
                let is_edid = name == "EDID";
                drmModeFreeProperty(prop);
                if !is_edid {
                    continue;
                }
                let blob_id = *conn.prop_values.add(i) as u32;
                let blob = drmModeGetPropertyBlob(fd, blob_id);
                if blob.is_null() {
                    continue;
                }
                let bytes = if !(*blob).data.is_null() && (*blob).length > 0 {
                    let len = (*blob).length as usize;
                    let raw = std::slice::from_raw_parts((*blob).data as *const u8, len);
                    Some(raw.to_vec())
                } else {
                    None
                };
                drmModeFreePropertyBlob(blob);
                return bytes;
            }
        }
        None
    }

    fn walk_connectors(node: &str, with_edid: bool) -> Vec<Connector> {
        let mut out = Vec::new();
        let path = format!("/dev/dri/{node}");
        // Read-only is enough for connector, mode and property queries and
        // avoids asking for DRM master access.
        let Ok(file) = fs::File::open(&path) else {
            return out;
        };
        let fd = file.as_raw_fd();
        unsafe {
            let res = drmModeGetResources(fd);
            if res.is_null() {
                return out;
            }
            let count = (*res).count_connectors.max(0) as usize;
            if !(*res).connectors.is_null() {
                for i in 0..count {
                    let id = *(*res).connectors.add(i);
                    let c = drmModeGetConnector(fd, id);
                    if c.is_null() {
                        continue;
                    }
                    let kind = type_name((*c).connector_type);
                    let type_id = (*c).connector_type_id;
                    let connected = (*c).connection == 1; // DRM_MODE_CONNECTED
                    let mode = if (*c).count_modes > 0 && !(*c).modes.is_null() {
                        let m = &*(*c).modes;
                        (m.hdisplay > 0 && m.vdisplay > 0)
                            .then(|| format!("{}x{}", m.hdisplay, m.vdisplay))
                    } else {
                        None
                    };
                    // Disconnected connectors have no EDID blob; fetching it
                    // only adds property and blob round-trips.
                    let edid = if with_edid && connected {
                        edid_of(fd, &*c)
                    } else {
                        None
                    };
                    out.push(Connector {
                        name: format!("{node}-{kind}-{type_id}"),
                        connected,
                        mode,
                        edid,
                    });
                    drmModeFreeConnector(c);
                }
            }
            drmModeFreeResources(res);
        }
        out
    }

    /// Connectors with modes and EDID, for the one-shot environment snapshot.
    pub(super) fn connectors(node: &str) -> Vec<Connector> {
        walk_connectors(node, true)
    }

    /// Connector names/modes without fetching EDID blobs.
    pub(super) fn connectors_brief(node: &str) -> Vec<Connector> {
        walk_connectors(node, false)
    }

    /// Count connected outputs without fetching EDID blobs.
    pub(super) fn connected_count(node: &str) -> usize {
        walk_connectors(node, false)
            .iter()
            .filter(|c| c.connected)
            .count()
    }
}

#[cfg(target_os = "freebsd")]
pub fn outputs() -> Vec<Output> {
    let mut out = Vec::new();
    for node in freebsd_display::card_nodes() {
        for c in freebsd_display::connectors_brief(&node) {
            out.push(Output {
                connector: c.name,
                connected: c.connected,
                mode: c.mode,
            });
        }
    }
    out.sort_by(|a, b| a.connector.cmp(&b.connector));
    out
}

#[cfg(target_os = "linux")]
fn display_probe() -> (Vec<Output>, Option<f64>) {
    let outs = outputs();
    let refresh = outs
        .iter()
        .find(|o| o.connected)
        .and_then(|o| edid_refresh(&o.connector));
    (outs, refresh)
}

#[cfg(target_os = "freebsd")]
fn display_probe() -> (Vec<Output>, Option<f64>) {
    let mut outs = Vec::new();
    let mut refresh = None;
    for node in freebsd_display::card_nodes() {
        for c in freebsd_display::connectors(&node) {
            if c.connected && refresh.is_none() {
                refresh = c.edid.as_deref().and_then(edid_refresh_from_bytes);
            }
            outs.push(Output {
                connector: c.name,
                connected: c.connected,
                mode: c.mode,
            });
        }
    }
    outs.sort_by(|a, b| a.connector.cmp(&b.connector));
    (outs, refresh)
}

#[cfg(target_os = "freebsd")]
pub fn backlight() -> Option<Backlight> {
    use std::ffi::CStr;
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct BacklightProps {
        brightness: u32,
        nlevels: u32,
        levels: [u32; 100],
    }

    #[repr(C)]
    struct BacklightInfo {
        name: [std::ffi::c_char; 64],
        kind: std::ffi::c_int,
    }

    const fn ioc(inout: u64, group: u8, num: u8, len: usize) -> libc::c_ulong {
        ((inout << 30) | (((len as u64) & 0x1fff) << 16) | ((group as u64) << 8) | num as u64)
            as libc::c_ulong
    }
    const GET_STATUS: libc::c_ulong = ioc(3, b'G', 0, std::mem::size_of::<BacklightProps>());
    const GET_INFO: libc::c_ulong = ioc(3, b'G', 2, std::mem::size_of::<BacklightInfo>());

    let rd = fs::read_dir("/dev/backlight").ok()?;
    let mut paths: Vec<_> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("backlight"))
        })
        .collect();
    paths.sort();
    let mut fallback: Option<Backlight> = None;
    for path in paths {
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let fd = file.as_raw_fd();
        let mut props = BacklightProps {
            brightness: 0,
            nlevels: 0,
            levels: [0; 100],
        };
        if unsafe { libc::ioctl(fd, GET_STATUS, &mut props) } != 0 {
            continue;
        }
        let mut info = BacklightInfo {
            name: [0; 64],
            kind: -1,
        };
        let mut name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut panel = true;
        if unsafe { libc::ioctl(fd, GET_INFO, &mut info) } == 0 {
            let got = unsafe { CStr::from_ptr(info.name.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            if !got.is_empty() {
                name = got;
            }
            panel = info.kind == 0; // BACKLIGHT_TYPE_PANEL
        }
        let max = if props.nlevels > 0 && props.nlevels as usize <= props.levels.len() {
            props.levels[..props.nlevels as usize]
                .iter()
                .copied()
                .max()
                .map(|v| v as u64)
                .filter(|v| *v > 0)
                .unwrap_or(100)
        } else {
            100
        };
        let candidate = Backlight {
            name,
            value: props.brightness as u64,
            max,
        };
        if panel {
            return Some(candidate);
        }
        if fallback.is_none() {
            fallback = Some(candidate);
        }
    }
    fallback
}

/// EDID refresh of the first connected output, when a detailed timing exists.
#[cfg(target_os = "linux")]
pub fn first_output_refresh() -> Option<f64> {
    outputs()
        .into_iter()
        .find(|o| o.connected)
        .and_then(|o| edid_refresh(&o.connector))
}

/// FreeBSD version of [`first_output_refresh`], reading the connector and its
/// EDID in one DRM pass instead of opening the card twice.
#[cfg(target_os = "freebsd")]
pub fn first_output_refresh() -> Option<f64> {
    for node in freebsd_display::card_nodes() {
        for c in freebsd_display::connectors(&node) {
            if c.connected {
                return c.edid.as_deref().and_then(edid_refresh_from_bytes);
            }
        }
    }
    None
}

/// Current physical mode of the first connected output.
pub fn drm_mode() -> Option<(String, i64)> {
    let outs = outputs();
    let o = outs.iter().find(|o| o.connected)?;
    let mode = o.mode.clone()?;
    let w = mode.split('x').next()?.parse().ok()?;
    Some((mode, w))
}

// ------------------------------------------------------------- system -----

#[cfg(target_os = "linux")]
pub fn performance_mode() -> String {
    match read("/sys/firmware/acpi/platform_profile").as_deref() {
        Some("low-power") => "Low power".into(),
        Some("balanced") => "Balanced".into(),
        Some("performance") => "Performance".into(),
        Some(other) if !other.is_empty() => other.into(),
        _ => cpu_governor().unwrap_or_else(|| "unknown".into()),
    }
}

#[cfg(target_os = "freebsd")]
pub fn performance_mode() -> String {
    if let Some(p) = proc::sysctl_string("hw.acpi.platform_profile") {
        return match p.as_str() {
            "low-power" => "Low power".into(),
            "balanced" => "Balanced".into(),
            "performance" => "Performance".into(),
            other if !other.is_empty() => other.into(),
            _ => "unknown".into(),
        };
    }
    if let Some(epp) = energy_preference() {
        return format!("EPP {epp}");
    }
    cpu_governor().unwrap_or_else(|| "unknown".into())
}

#[cfg(target_os = "linux")]
pub fn performance_mode_choices() -> String {
    read("/sys/firmware/acpi/platform_profile_choices").unwrap_or_default()
}

#[cfg(target_os = "freebsd")]
pub fn performance_mode_choices() -> String {
    proc::sysctl_string("hw.acpi.platform_profile_choices").unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub fn cpu_governor() -> Option<String> {
    read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
}

/// FreeBSD has no cpufreq governor: `hwpstate_intel` or another freq driver
/// owns frequency scaling, and its name is the closest equivalent.
#[cfg(target_os = "freebsd")]
pub fn cpu_governor() -> Option<String> {
    proc::sysctl_string("dev.cpufreq.0.freq_driver")
}

#[cfg(target_os = "linux")]
pub fn energy_preference() -> Option<String> {
    read("/sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference")
}

#[cfg(target_os = "freebsd")]
pub fn energy_preference() -> Option<String> {
    for i in 0..64 {
        if let Some(v) = proc::sysctl_u64(&format!("dev.hwpstate_intel.{i}.epp")) {
            return Some(v.to_string());
        }
    }
    None
}

/// Mean current CPU frequency across cores, in GHz.
#[cfg(target_os = "linux")]
pub fn cpu_current_ghz() -> Option<f64> {
    let rd = fs::read_dir("/sys/devices/system/cpu").ok()?;
    let mut sum = 0u64;
    let mut n = 0u64;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(num) = name.strip_prefix("cpu") else {
            continue;
        };
        if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Some(v) = proc::read_u64(&format!(
            "/sys/devices/system/cpu/{name}/cpufreq/scaling_cur_freq"
        )) {
            sum += v;
            n += 1;
        }
    }
    (n > 0).then(|| sum as f64 / n as f64 / 1_000_000.0)
}

#[cfg(target_os = "freebsd")]
pub fn cpu_current_ghz() -> Option<f64> {
    let ncpu = proc::sysctl_u64("hw.ncpu").unwrap_or(1).clamp(1, 1024) as usize;
    let mut sum = 0u64;
    let mut n = 0u64;
    for i in 0..ncpu {
        if let Some(v) = proc::sysctl_u64(&format!("dev.cpu.{i}.freq")) {
            sum += v;
            n += 1;
        }
    }
    (n > 0).then(|| sum as f64 / n as f64 / 1000.0)
}

/// Package temperature, if a zone names itself one.
#[cfg(target_os = "linux")]
pub fn package_temp_c() -> Option<f64> {
    let rd = fs::read_dir("/sys/class/thermal").ok()?;
    for e in rd.flatten() {
        let dir = e.path();
        let Ok(kind) = fs::read_to_string(dir.join("type")) else {
            continue;
        };
        let kind = kind.trim();
        if !(kind.contains("pkg") || kind.contains("x86_pkg") || kind == "TCPU") {
            continue;
        }
        if let Some(raw) = proc::read_u64(&dir.join("temp").to_string_lossy()) {
            return Some(raw as f64 / 1000.0);
        }
    }
    None
}

/// FreeBSD kernel sensors report tenths of a Kelvin.
#[cfg(target_os = "freebsd")]
pub fn package_temp_c() -> Option<f64> {
    let decikelvin = |raw: i64| (raw > 1000).then(|| raw as f64 / 10.0 - 273.15);
    let ncpu = proc::sysctl_u64("hw.ncpu").unwrap_or(1).clamp(1, 1024);
    let mut best: Option<f64> = None;
    for i in 0..ncpu {
        if let Some(raw) = proc::sysctl_i64(&format!("dev.cpu.{i}.temperature")) {
            if let Some(c) = decikelvin(raw) {
                best = Some(best.map_or(c, |b: f64| b.max(c)));
            }
        }
    }
    if best.is_some() {
        return best;
    }
    for i in 0..16 {
        if let Some(raw) = proc::sysctl_i64(&format!("hw.acpi.thermal.tz{i}.temperature")) {
            if let Some(c) = decikelvin(raw) {
                return Some(c);
            }
        }
    }
    None
}

/// True when the kernel exposes a RAPL throttle counter and any of them is set.
///
/// Domain 0 is not always the package (multi-socket, psys-first enumeration,
/// AMD), so walk the powercap tree instead of hardcoding one path.
#[cfg(target_os = "linux")]
pub fn throttled() -> bool {
    fn scan(dir: &std::path::Path, depth: u32) -> bool {
        let Ok(rd) = fs::read_dir(dir) else {
            return false;
        };
        let mut any = false;
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                any |= depth > 0 && scan(&path, depth - 1);
            } else if entry.file_name().to_string_lossy().ends_with("_throttle") {
                any |= proc::read_u64(&path.to_string_lossy()).unwrap_or(0) > 0;
            }
        }
        any
    }
    scan(std::path::Path::new("/sys/class/powercap"), 2)
}

/// FreeBSD exposes no RAPL throttle event counter; report not throttled
/// rather than inventing a Linux powercap reading.
#[cfg(target_os = "freebsd")]
pub fn throttled() -> bool {
    false
}

/// The highest `(some, full)` avg10 across the measured cgroups.
///
/// Pressure is a share of wall time, so sibling cgroups cannot be added: a
/// task in the login scope and one in the user manager can stall at the same
/// instant. Reading only the primary would hide a panel or portal stalling in
/// the other half, so the reported value is the maximum, a floor for the
/// desktop rather than a sum that double-counts.
#[cfg(target_os = "linux")]
pub fn psi_max(file: &str) -> Option<(f64, f64)> {
    let mut some = 0.0f64;
    let mut full = 0.0f64;
    let mut any = false;
    for cg in proc::session_cgroups() {
        if let Some((s, f)) = psi(cg, file) {
            any = true;
            // Each component has its own maximum: a cgroup with some=10/full=0
            // must not hide full=9 from another cgroup.
            some = some.max(s);
            full = full.max(f);
        }
    }
    any.then_some((some, full))
}

/// PSI is a Linux cgroup v2 interface; FreeBSD has no equivalent, so pressure
/// stalls are unavailable rather than zero.
#[cfg(target_os = "freebsd")]
pub fn psi_max(_file: &str) -> Option<(f64, f64)> {
    None
}

#[cfg(target_os = "linux")]
pub fn psi(c: &std::path::Path, file: &str) -> Option<(f64, f64)> {
    let s = fs::read_to_string(c.join(file)).ok()?;
    let mut some = 0.0;
    let mut full = 0.0;
    for line in s.lines() {
        let mut it = line.split_whitespace();
        let Some(kind) = it.next() else { continue };
        let Some(avg10) = it
            .find_map(|kv| kv.strip_prefix("avg10="))
            .and_then(|v| v.parse::<f64>().ok())
        else {
            continue;
        };
        if kind == "some" {
            some = avg10;
        } else if kind == "full" {
            full = avg10;
        }
    }
    Some((some, full))
}

#[cfg(target_os = "linux")]
pub fn total_ram_mib() -> (f64, f64) {
    let s = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let get = |k: &str| {
        s.lines()
            .find(|l| l.split_whitespace().next() == Some(k))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())
            .unwrap_or(0.0)
            / 1024.0
    };
    (get("MemTotal:"), get("MemAvailable:"))
}

#[cfg(target_os = "freebsd")]
pub fn total_ram_mib() -> (f64, f64) {
    let pagesize = proc::sysctl_u64("hw.pagesize").unwrap_or(4096).max(1);
    let total_bytes = proc::sysctl_u64("hw.physmem")
        .or_else(|| {
            proc::sysctl_u64("vm.stats.vm.v_page_count").map(|p| p.saturating_mul(pagesize))
        })
        .unwrap_or(0);
    let total = total_bytes as f64 / 1_048_576.0;
    let mut free_pages = proc::sysctl_u64("vm.stats.vm.v_free_count").unwrap_or(0);
    free_pages += proc::sysctl_u64("vm.stats.vm.v_inactive_count").unwrap_or(0);
    free_pages += proc::sysctl_u64("vm.stats.vm.v_laundry_count").unwrap_or(0);
    free_pages += proc::sysctl_u64("vm.stats.vm.v_cache_count").unwrap_or(0);
    let avail = (free_pages.saturating_mul(pagesize) as f64 / 1_048_576.0).min(total);
    (total, avail)
}

#[cfg(target_os = "linux")]
pub fn cpu_model() -> String {
    read("/proc/cpuinfo")
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name"))
                .map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(target_os = "freebsd")]
pub fn cpu_model() -> String {
    proc::sysctl_string("hw.model")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(target_os = "linux")]
pub fn cpu_topology() -> (usize, usize) {
    let s = read("/proc/cpuinfo").unwrap_or_default();
    let mut threads = 0usize;
    let mut physical = String::new();
    let mut cores = std::collections::HashSet::new();
    for line in s.lines() {
        if line.starts_with("processor") {
            threads += 1;
        } else if let Some(v) = line.strip_prefix("physical id") {
            physical = v.trim_start_matches(':').trim().to_string();
        } else if let Some(v) = line.strip_prefix("core id") {
            cores.insert((
                physical.clone(),
                v.trim_start_matches(':').trim().to_string(),
            ));
        }
    }
    let cores = if cores.is_empty() {
        threads
    } else {
        cores.len()
    };
    (cores, threads)
}

#[cfg(target_os = "freebsd")]
pub fn cpu_topology() -> (usize, usize) {
    let threads = proc::sysctl_u64("hw.ncpu")
        .or_else(|| proc::sysctl_u64("kern.smp.cpus"))
        .unwrap_or(1)
        .max(1) as usize;
    let tpc = proc::sysctl_u64("kern.smp.threads_per_core")
        .unwrap_or(1)
        .max(1) as usize;
    let cores = proc::sysctl_u64("kern.smp.cores")
        .map(|v| v as usize)
        .filter(|v| *v > 0)
        .unwrap_or_else(|| (threads / tpc).max(1));
    (cores, threads)
}

#[cfg(target_os = "linux")]
pub fn cpu_max_ghz() -> Option<f64> {
    let mut best = 0u64;
    let rd = fs::read_dir("/sys/devices/system/cpu").ok()?;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(num) = name.strip_prefix("cpu") else {
            continue;
        };
        if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Some(v) = proc::read_u64(&format!(
            "/sys/devices/system/cpu/{name}/cpufreq/cpuinfo_max_freq"
        )) {
            best = best.max(v);
        }
    }
    (best > 0).then(|| best as f64 / 1_000_000.0)
}

#[cfg(target_os = "freebsd")]
pub fn cpu_max_ghz() -> Option<f64> {
    let ncpu = proc::sysctl_u64("hw.ncpu").unwrap_or(1).clamp(1, 1024);
    let mut best_mhz = proc::sysctl_u64("hw.clockrate").unwrap_or(0);
    for i in 0..ncpu {
        if let Some(levels) = proc::sysctl_string(&format!("dev.cpu.{i}.freq_levels")) {
            for token in levels.split_whitespace() {
                let freq = token.split('/').next().unwrap_or(token);
                if let Ok(mhz) = freq.parse::<u64>() {
                    best_mhz = best_mhz.max(mhz);
                }
            }
        }
    }
    (best_mhz > 0).then(|| best_mhz as f64 / 1000.0)
}

pub fn os_name() -> String {
    let s = read("/etc/os-release").unwrap_or_default();
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
            let v = v.trim().trim_matches('"');
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    #[cfg(target_os = "freebsd")]
    {
        let release = kernel_release();
        let ostype = proc::sysctl_string("kern.ostype").unwrap_or_default();
        let line = format!("{ostype} {release}").trim().to_string();
        if !line.is_empty() {
            return line;
        }
    }
    "unknown".into()
}

#[cfg(target_os = "linux")]
pub fn kernel_release() -> String {
    read("/proc/sys/kernel/osrelease").unwrap_or_default()
}

#[cfg(target_os = "freebsd")]
pub fn kernel_release() -> String {
    proc::sysctl_string("kern.osrelease").unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub fn kernel_label() -> String {
    format!("Linux {}", kernel_release())
}

#[cfg(target_os = "freebsd")]
pub fn kernel_label() -> String {
    let ostype = proc::sysctl_string("kern.ostype").unwrap_or_else(|| "FreeBSD".into());
    format!("{ostype} {}", kernel_release())
}

#[derive(Clone, Debug, Default)]
pub struct GpuInfo {
    pub name: String,
    pub driver: String,
    pub pci_id: String,
    pub pci_slot: String,
    /// The rest of the machine's GPUs, as "name · driver".
    pub others: Vec<String>,
}

/// Human name for a PCI id from the pci.ids database. Distros disagree on
/// where it lives: hwdata on Arch/Fedora, misc on Debian, pciutils elsewhere.
/// Falls back to the bare id: a wrong name is worse than none.
///
/// The file is ~1.6 MB and was re-scanned per card, twice per start. Parse it
/// once into a map of the ids it actually contains.
fn pci_name(id: &str) -> Option<String> {
    static IDS: OnceLock<Option<HashMap<(String, String), String>>> = OnceLock::new();
    let ids = IDS.get_or_init(|| {
        for path in [
            "/usr/share/hwdata/pci.ids",
            "/usr/local/share/hwdata/pci.ids",
            "/usr/local/share/pciids/pci.ids",
            "/usr/share/misc/pci.ids",
            "/usr/share/pci.ids",
            "/var/lib/pciutils/pci.ids",
        ] {
            let Ok(text) = fs::read_to_string(path) else {
                continue;
            };
            let mut map = HashMap::new();
            let mut vendor = String::new();
            for line in text.lines() {
                if line.starts_with('#') || line.trim().is_empty() {
                    continue;
                }
                if !line.starts_with('\t') {
                    vendor = line
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    continue;
                }
                if line.starts_with("\t\t") || vendor.is_empty() {
                    continue;
                }
                let mut it = line.trim_start().splitn(2, char::is_whitespace);
                let Some(dev) = it.next() else { continue };
                let name = it.next().unwrap_or("").trim();
                if !name.is_empty() {
                    map.insert((vendor.clone(), dev.to_ascii_lowercase()), name.to_string());
                }
            }
            return Some(map);
        }
        None
    });
    let (vendor, device) = id.split_once(':')?;
    ids.as_ref()?
        .get(&(vendor.to_ascii_lowercase(), device.to_ascii_lowercase()))
        .cloned()
}

fn pci_vendor_name(id: &str) -> Option<&'static str> {
    Some(match id.split(':').next()?.to_ascii_lowercase().as_str() {
        "1002" => "AMD",
        "8086" => "Intel",
        "10de" => "NVIDIA",
        "13b5" => "ARM",
        "5143" => "Qualcomm",
        "1af4" => "virtio",
        "1414" => "Microsoft",
        "1ae0" => "Google",
        _ => return None,
    })
}

/// One `/sys/class/drm/cardN`, with what the kernel exposes about it.
#[derive(Clone, Debug, Default)]
struct Card {
    node: String,
    driver: String,
    pci_id: String,
    slot: String,
    drm_name: String,
    boot_vga: bool,
    connected: usize,
    /// The compositor has this device open (card or render node).
    used: bool,
}

/// DRM devices the given process holds open. A compositor usually opens the
/// render node, not the card node, so both map back to the same `device`.
#[cfg(target_os = "linux")]
fn drm_devices_used(pid: u32) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return out;
    };
    for e in rd.flatten() {
        let Ok(target) = fs::read_link(e.path()) else {
            continue;
        };
        let Some(name) = target.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("card") || name.starts_with("renderD")) {
            continue;
        }
        if let Ok(dev) = fs::canonicalize(format!("/sys/class/drm/{name}/device")) {
            if !out.contains(&dev) {
                out.push(dev);
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn drm_cards(compositor: Option<u32>) -> Vec<Card> {
    let used = compositor.map(drm_devices_used).unwrap_or_default();
    let Ok(rd) = fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut cards = Vec::new();
    for e in rd.flatten() {
        let node = e.file_name().to_string_lossy().to_string();
        let Some(num) = node.strip_prefix("card") else {
            continue;
        };
        if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let dev = e.path().join("device");
        let uevent = read(&dev.join("uevent").to_string_lossy()).unwrap_or_default();
        let mut map = HashMap::new();
        for line in uevent.lines() {
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k.to_string(), v.to_string());
            }
        }
        // The uevent is the fastest source, but platform GPUs often omit the
        // driver there: the symlink the driver core creates is authoritative.
        let driver = map
            .get("DRIVER")
            .cloned()
            .filter(|d| !d.is_empty())
            .or_else(|| {
                fs::read_link(dev.join("driver"))
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            })
            .unwrap_or_default();
        let pci_id = map
            .get("PCI_ID")
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .or_else(|| {
                let vendor = read(&dev.join("vendor").to_string_lossy())?;
                let device = read(&dev.join("device").to_string_lossy())?;
                Some(format!(
                    "{}:{}",
                    vendor.trim().trim_start_matches("0x").to_ascii_lowercase(),
                    device.trim().trim_start_matches("0x").to_ascii_lowercase()
                ))
            })
            .unwrap_or_default();
        let slot = map
            .get("PCI_SLOT_NAME")
            .cloned()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                fs::canonicalize(&dev)
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            })
            .unwrap_or_default();
        let connected = fs::read_dir("/sys/class/drm")
            .map(|rd| {
                rd.flatten()
                    .filter(|o| {
                        let name = o.file_name().to_string_lossy().to_string();
                        name.starts_with(&format!("{node}-"))
                            && read(&o.path().join("status").to_string_lossy()).as_deref()
                                == Some("connected")
                    })
                    .count()
            })
            .unwrap_or(0);
        cards.push(Card {
            node,
            driver,
            pci_id,
            slot,
            drm_name: map.get("DRM_NAME").cloned().unwrap_or_default(),
            boot_vga: proc::read_u64(&dev.join("boot_vga").to_string_lossy()) == Some(1),
            connected,
            used: fs::canonicalize(&dev)
                .map(|p| used.contains(&p))
                .unwrap_or(false),
        });
    }
    cards
}

/// FreeBSD DRM cards come from `hw.dri.<minor>.*` and `dev.drm.<minor>.*`
/// sysctls; no `/sys/class/drm` exists on this platform.
#[cfg(target_os = "freebsd")]
fn drm_cards(compositor: Option<u32>) -> Vec<Card> {
    let open = compositor.map(proc::open_dri_paths).unwrap_or_default();
    let mut cards = Vec::new();
    for minor in 0..128u32 {
        let node = format!("card{minor}");
        if !std::path::Path::new(&format!("/dev/dri/{node}")).exists() {
            continue;
        }
        let Some(raw_name) = proc::sysctl_string(&format!("hw.dri.{minor}.name")) else {
            continue;
        };
        let drm_name = raw_name.trim().to_string();
        let driver = drm_name.split_whitespace().next().unwrap_or("").to_string();
        let pci_id = proc::sysctl_string(&format!("dev.drm.{minor}.PCI_ID"))
            .or_else(|| proc::sysctl_string(&format!("dev.drm.{}.PCI_ID", minor + 128)))
            .map(|v| v.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let slot = proc::sysctl_string(&format!("hw.dri.{minor}.busid"))
            .map(|v| v.trim().trim_start_matches("pci:").to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default();
        let connected = freebsd_display::connected_count(&node);
        let mut used = open.iter().any(|p| p.ends_with(&format!("/{node}")));
        if !used && !pci_id.is_empty() {
            for path in &open {
                let Some(r) = path
                    .rsplit('/')
                    .next()
                    .and_then(|n| n.strip_prefix("renderD"))
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                let same = proc::sysctl_string(&format!("dev.drm.{r}.PCI_ID"))
                    .map(|v| v.trim().to_ascii_lowercase())
                    .is_some_and(|v| v == pci_id);
                if same {
                    used = true;
                    break;
                }
            }
        }
        cards.push(Card {
            node,
            driver,
            pci_id,
            slot,
            drm_name,
            boot_vga: false,
            connected,
            used,
        });
    }
    cards
}

impl Card {
    /// Which card a benchmark run is about: the one the compositor renders
    /// with, then the boot display, then whichever has a monitor attached. A
    /// virtual or unbound device only wins when it is the only one there.
    fn rank(&self) -> i32 {
        let virtual_driver = matches!(
            self.driver.as_str(),
            "" | "vgem" | "vkms" | "simpledrm" | "simpledrmfb"
        );
        let mut score = 0;
        if self.used {
            score += 100;
        }
        if !virtual_driver {
            score += 20;
        }
        if self.boot_vga {
            score += 10;
        }
        if self.connected > 0 {
            score += 5;
        }
        if !self.pci_id.is_empty() {
            score += 2;
        }
        score
    }

    fn name(&self) -> String {
        if let Some(n) = pci_name(&self.pci_id) {
            return n;
        }
        if !self.drm_name.is_empty() && self.drm_name != "unknown" {
            return self.drm_name.clone();
        }
        if self.pci_id.is_empty() {
            if !self.driver.is_empty() {
                return format!("{} GPU", self.driver);
            }
            return "unknown GPU".into();
        }
        match pci_vendor_name(&self.pci_id) {
            Some(vendor) => format!("{vendor} GPU {}", self.pci_id),
            None => format!("GPU {}", self.pci_id),
        }
    }

    fn describe(&self) -> String {
        if self.driver.is_empty() {
            self.name()
        } else {
            format!("{} · {}", self.name(), self.driver)
        }
    }
}

pub fn gpu_info(compositor: Option<u32>) -> GpuInfo {
    let mut cards = drm_cards(compositor);
    // Stable order for equal ranks: card0 first, then card1, …
    cards.sort_by(|a, b| b.rank().cmp(&a.rank()).then_with(|| a.node.cmp(&b.node)));
    let Some(primary) = cards.first() else {
        return GpuInfo {
            name: "unknown GPU".into(),
            ..Default::default()
        };
    };
    GpuInfo {
        name: primary.name(),
        driver: primary.driver.clone(),
        pci_id: primary.pci_id.clone(),
        pci_slot: primary.slot.clone(),
        others: cards[1..].iter().map(Card::describe).collect(),
    }
}

/// Pull a Mesa version out of a mapped library path. Two spellings occur:
/// the classic `libgallium-25.1.0.so` soname, and Nix store paths such as
/// `<hash>-mesa-25.1.0/lib/libvulkan_intel.so`, where the driver loaded by
/// GTK may not be gallium at all.
fn mesa_version_from_path(path: &str) -> Option<String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if let Some(rest) = name.strip_prefix("libgallium-") {
        let v = rest.split(".so").next().unwrap_or(rest);
        let v = v.split('-').next().unwrap_or(v);
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    for component in path.split('/') {
        let parts: Vec<&str> = component.split('-').collect();
        if let Some(pos) = parts.iter().position(|p| *p == "mesa") {
            if let Some(v) = parts.get(pos + 1) {
                if !v.is_empty() && v.as_bytes()[0].is_ascii_digit() {
                    return Some((*v).to_string());
                }
            }
        }
    }
    None
}

/// Read the mapped library paths of one process.
#[cfg(target_os = "linux")]
fn mapped_library_paths(pid: u32) -> Option<Vec<String>> {
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    Some(
        maps.lines()
            .filter_map(|l| l.split_whitespace().nth(5).map(str::to_string))
            .collect(),
    )
}

#[cfg(target_os = "freebsd")]
fn mapped_library_paths(pid: u32) -> Option<Vec<String>> {
    proc::mapped_paths(pid)
}

/// Which Mesa version is actually in use.
///
/// On NixOS several versions can live in /nix/store at once, so scanning the
/// usual /usr/lib directories is not just incomplete, it can be wrong. The
/// compositor is the authoritative user: it mapped the Mesa doing the
/// rendering for this session. Our own process is second, because `--check`
/// and the result JSON collect system info before GTK has created a GL
/// context. The soname scan is a last resort for other distros.
pub fn mesa_version(compositor_pid: Option<u32>) -> String {
    let sources = compositor_pid
        .into_iter()
        .chain(std::iter::once(std::process::id()));
    for pid in sources {
        let Some(paths) = mapped_library_paths(pid) else {
            continue;
        };
        for path in paths {
            if let Some(v) = mesa_version_from_path(&path) {
                return v;
            }
        }
    }
    // Fallback for a compositor with no Mesa library mapped (pure software
    // rendering, restricted /proc): look at the installed soname as before.
    for dir in [
        "/usr/lib",
        "/usr/lib64",
        "/usr/lib/x86_64-linux-gnu",
        "/usr/local/lib",
    ] {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(v) = mesa_version_from_path(&name) {
                return v;
            }
        }
    }
    "unknown".into()
}

pub fn fmt_mib(v: f64) -> String {
    if v >= 1024.0 {
        format!("{:.2} GiB", v / 1024.0)
    } else {
        format!("{v:.0} MiB")
    }
}

/// Working set first, the whole cgroup in brackets: the gap is page cache, and
/// confusing the two is what makes naive "memory usage" comparisons jump.
#[cfg(target_os = "linux")]
pub fn fmt_mem(s: &Snapshot) -> String {
    format!(
        "{} (cgroup {})",
        fmt_mib(s.working_set_mib()),
        fmt_mib(s.total_mib)
    )
}

/// On FreeBSD the working set and total are both the login session's resident
/// set; say that instead of printing the same number twice.
#[cfg(target_os = "freebsd")]
pub fn fmt_mem(s: &Snapshot) -> String {
    format!("{} (session RSS)", fmt_mib(s.working_set_mib()))
}

pub fn fmt_pct(v: f64) -> String {
    if v < 1.0 {
        format!("{v:.2}%")
    } else {
        format!("{v:.1}%")
    }
}

// ------------------------------------------------------------------ env ----

/// Everything that must match for two runs to be comparable.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Env {
    pub cpu: String,
    pub cpu_cores: usize,
    pub cpu_threads: usize,
    pub cpu_max_ghz: Option<f64>,
    pub gpu: String,
    pub gpu_driver: String,
    pub gpu_pci: String,
    pub mesa: String,
    pub os: String,
    pub kernel: String,
    pub display: Display,
    pub profile: String,
    pub governor: String,
    pub epp: String,
    pub temp_c: Option<f64>,
    pub cpu_ghz: Option<f64>,
    pub throttled: bool,
    /// short hash of the compositor's own configuration
    pub config_hash: Option<String>,
}

impl Env {
    pub fn collect(hint: DisplayHint, compositor: Option<&proc::Compositor>) -> Self {
        let (cores, threads) = cpu_topology();
        let gpu = gpu_info(compositor.map(|c| c.pid));
        Self {
            cpu: cpu_model(),
            cpu_cores: cores,
            cpu_threads: threads,
            cpu_max_ghz: cpu_max_ghz(),
            gpu: gpu.name,
            gpu_driver: gpu.driver,
            gpu_pci: gpu.pci_id,
            mesa: mesa_version(compositor.map(|c| c.pid)),
            os: os_name(),
            kernel: kernel_release(),
            display: display(hint),
            profile: performance_mode(),
            governor: cpu_governor().unwrap_or_default(),
            epp: energy_preference().unwrap_or_default(),
            temp_c: package_temp_c(),
            cpu_ghz: cpu_current_ghz(),
            throttled: throttled(),
            config_hash: compositor.and_then(|c| proc::config_hash(&c.name)),
        }
    }

    /// Percent difference between the display side of two runs, for the report.
    pub fn display_delta(&self, other: &Env) -> Option<String> {
        let (a, b) = (&self.display, &other.display);
        let mut diffs = Vec::new();
        if a.mode != b.mode {
            diffs.push(format!("mode {} vs {}", a.mode, b.mode));
        }
        let hz = |d: &Display| d.refresh_hz.or(d.compositor_hz).unwrap_or(0.0);
        if (hz(a) - hz(b)).abs() > 0.5 {
            diffs.push(format!("refresh {:.0} vs {:.0} Hz", hz(a), hz(b)));
        }
        if (a.scale - b.scale).abs() > 0.01 && a.scale > 0.0 && b.scale > 0.0 {
            diffs.push(format!("scale {:.2} vs {:.2}", a.scale, b.scale));
        }
        if let (Some(x), Some(y)) = (a.brightness, b.brightness) {
            if x.abs_diff(y) > 3 {
                diffs.push(format!("brightness {x} vs {y}"));
            }
        }
        (!diffs.is_empty()).then(|| diffs.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_has_a_session_and_no_nan() {
        let s = Snapshot::take(None);
        // A container or a CI runner has no login session scope, so there is
        // no working set to assert on: skip instead of failing a build for a
        // property of the machine, not of the code.
        #[cfg(target_os = "linux")]
        if !proc::session_cgroups()
            .iter()
            .all(|d| d.join("memory.current").exists())
        {
            eprintln!("skipping: no session cgroup on this machine");
            return;
        }
        #[cfg(target_os = "freebsd")]
        if proc::session_pids().is_empty() {
            eprintln!("skipping: no FreeBSD login session");
            return;
        }
        assert!(s.working_set_mib() > 0.0);
        assert!(s.cpu_usec > 0);
        assert!(!s.working_set_mib().is_nan());
    }

    #[test]
    fn begin_and_end_measure_the_actual_wall_clock() {
        let a = Snapshot::begin(None);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let b = Snapshot::end(None);
        let elapsed = b.at.saturating_duration_since(a.at).as_secs_f64();
        assert!(elapsed >= 0.02, "elapsed was {elapsed:.3} s");
        let (cpu, comp) = a.delta_cpu(&b, elapsed);
        assert!(cpu.is_finite() && cpu >= 0.0);
        assert_eq!(comp, 0.0, "no compositor pid was given");
        assert!(b.cpu_usec >= a.cpu_usec);
    }

    #[test]
    fn display_delta_notices_a_refresh_change() {
        let mut a = Env::default();
        let mut b = Env::default();
        a.display.mode = "3120x2080".into();
        b.display.mode = "3120x2080".into();
        a.display.refresh_hz = Some(120.0);
        b.display.refresh_hz = Some(60.0);
        assert!(a.display_delta(&b).is_some());
        b.display.refresh_hz = Some(120.0);
        assert!(a.display_delta(&b).is_none());
    }

    #[test]
    fn the_card_the_compositor_uses_wins() {
        let fallback = Card {
            node: "card0".into(),
            driver: "simpledrm".into(),
            ..Default::default()
        };
        let amd = Card {
            node: "card1".into(),
            driver: "amdgpu".into(),
            pci_id: "1002:15d8".into(),
            used: true,
            ..Default::default()
        };
        assert!(amd.rank() > fallback.rank());
        // a real driver beats a virtual one even without an attached monitor
        let real = Card {
            node: "card2".into(),
            driver: "i915".into(),
            ..Default::default()
        };
        assert!(real.rank() > fallback.rank());
    }

    #[test]
    fn gpu_names_fall_back_to_the_vendor() {
        let amd = Card {
            pci_id: "1002:ffff".into(),
            ..Default::default()
        };
        assert_eq!(amd.name(), "AMD GPU 1002:ffff");
        let unknown = Card {
            pci_id: "ffff:ffff".into(),
            ..Default::default()
        };
        assert_eq!(unknown.name(), "GPU ffff:ffff");
        let platform = Card {
            driver: "msm".into(),
            ..Default::default()
        };
        assert_eq!(platform.name(), "msm GPU");
    }

    #[test]
    fn mesa_version_comes_from_the_loaded_library_path() {
        // The classic soname and the Nix store spelling of the same idea.
        assert_eq!(
            mesa_version_from_path("/usr/lib/x86_64-linux-gnu/libgallium-25.1.0.so"),
            Some("25.1.0".into())
        );
        assert_eq!(
            mesa_version_from_path("/nix/store/abc123-mesa-26.3.0/lib/libvulkan_intel.so"),
            Some("26.3.0".into())
        );
        assert_eq!(
            mesa_version_from_path("/nix/store/abc-graphics-drivers/lib/libgallium-26.2.5.so"),
            Some("26.2.5".into())
        );
        // An unrelated path, and a "mesa" component not followed by a version.
        assert_eq!(
            mesa_version_from_path("/usr/lib/libwayland-client.so.0"),
            None
        );
        assert_eq!(mesa_version_from_path("/opt/mesa-demos/bin/glxinfo"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn psi_skips_malformed_lines_and_keeps_both_components() {
        let dir = std::env::temp_dir().join(format!("wcb-psi-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cpu.pressure");
        std::fs::write(
            &file,
            "some avg10=10.00 avg60=1.00 avg300=0.10 total=100\n\
             \n\
             malformed line\n\
             full avg10=9.50 avg60=0.50 avg300=0.05 total=50\n\
             full avg10=oops\n",
        )
        .unwrap();
        assert_eq!(psi(&dir, "cpu.pressure"), Some((10.0, 9.5)));
        std::fs::remove_dir_all(&dir).ok();
    }
}
