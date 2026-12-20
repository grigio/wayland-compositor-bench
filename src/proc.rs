//! The measurement layer: session scope and memory, processes and threads,
//! per-client GPU counters (Linux) and the compositor socket owner.
//! Nothing here schedules, renders or sleeps.
//!
//! Two rules drive the code:
//!
//! - CPU time comes from low-overhead counters (`schedstat` in nanoseconds on
//!   Linux, process-aggregate `ki_rusage` in microseconds on FreeBSD, both
//!   exposed here in nanoseconds), not from tick-resolution process totals. At
//!   120 Hz a lean compositor burns ~2 ms of CPU per second; 10 ms tick
//!   granularity cannot see that.
//! - The compositor is the process that owns the `WAYLAND_DISPLAY` listening
//!   socket, not "the oldest process with a known name". Nested compositors and
//!   multi-seat setups make the name heuristic pick the wrong process.
//!
//! Linux reads `/proc` and the session's cgroup v2. FreeBSD uses native
//! `sysctl`, `libprocstat` and `KERN_PROC_SESSION`; the Linux-only paths are
//! compiled only on Linux and live in this file, while the FreeBSD backend is
//! `proc/freebsd.rs`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "freebsd")]
pub use freebsd::*;

pub fn read(path: &str) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

#[cfg(target_os = "linux")]
pub fn read_u64(path: &str) -> Option<u64> {
    read(path)?.parse().ok()
}

/// One pass over Linux `memory.stat`, or the FreeBSD vmmap classification, for
/// every session memory field we report.
#[derive(Clone, Copy, Debug, Default)]
pub struct MemStat {
    pub anon: f64,
    pub file: f64,
    pub shmem: f64,
    pub kernel: f64,
    #[cfg(target_os = "linux")]
    pub slab: f64,
    #[cfg(target_os = "linux")]
    pub sock: f64,
}

// ---------------------------------------------------------------- cgroup ---

/// Which kind of cgroup holds the session.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    /// A logind login session scope, `session-N.scope`.
    Login,
    /// The systemd user manager, `user@UID.service`. Desktops that run the
    /// compositor as a user service (GNOME, Plasma 6) keep the whole session —
    /// shell, session services and app scopes — here, outside the login
    /// session scope.
    UserManager,
    /// The login session scope *and* the user manager. A desktop can span
    /// both: logind starts the compositor in `session-N.scope`, while a panel,
    /// notification daemon or portal started from a systemd user unit lives
    /// under `user@UID.service` (labwc + Noctalia, a compositor plus a
    /// user-service shell). Measuring only one of the two halves would compare
    /// half a desktop.
    LoginAndUserManager,
    /// The user slice, which also contains other sessions of the same user.
    /// Only used when neither of the above is available.
    UserSlice,
}

#[cfg(target_os = "linux")]
impl Scope {
    /// True when every process below the directory belongs to this session.
    fn exact(self) -> bool {
        self != Scope::UserSlice
    }
}

#[cfg(target_os = "linux")]
struct ScopeDir {
    /// One directory normally; the login scope plus the user manager when the
    /// desktop spans both. Disjoint subtrees, so their counters add up.
    dirs: Vec<PathBuf>,
    kind: Scope,
}

/// Combine the scope the benchmark runs in with the systemd user manager.
///
/// A login session scope and `user@UID.service` are siblings under
/// `user.slice`, so a desktop that puts the compositor in one and the panel in
/// the other must be measured as the union. Pure so the rule is testable
/// without cgroup v2.
#[cfg(target_os = "linux")]
fn combine_scopes(
    primary: PathBuf,
    kind: Scope,
    user_manager: Option<PathBuf>,
) -> (Vec<PathBuf>, Scope) {
    if kind == Scope::Login {
        if let Some(um) = user_manager {
            if um != primary {
                return (vec![primary, um], Scope::LoginAndUserManager);
            }
        }
    }
    (vec![primary], kind)
}

/// `/proc/self/cgroup`'s cgroup v2 path → the directory to measure.
///
/// A terminal started by GNOME Shell runs in
/// `.../user@1000.service/app.slice/app-gnome-….scope`, so its own path has no
/// `session-N.scope` at all. Looking only for a login session scope therefore
/// dropped to the user slice, which also holds other logins; the user manager
/// is the scope that actually contains this desktop.
#[cfg(target_os = "linux")]
fn resolve_scope(path: &str, uid: u32) -> (PathBuf, Scope) {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for (i, seg) in segs.iter().enumerate() {
        let kind = if seg.starts_with("session-") && seg.ends_with(".scope") {
            Scope::Login
        } else if seg.starts_with("user@") && seg.ends_with(".service") {
            Scope::UserManager
        } else {
            continue;
        };
        let mut dir = PathBuf::from("/sys/fs/cgroup");
        for s in &segs[..=i] {
            dir.push(s);
        }
        return (dir, kind);
    }
    (
        PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice")),
        Scope::UserSlice,
    )
}

#[cfg(target_os = "linux")]
fn scope_dir() -> &'static ScopeDir {
    static SCOPE: OnceLock<ScopeDir> = OnceLock::new();
    SCOPE.get_or_init(|| {
        let raw = read("/proc/self/cgroup").unwrap_or_default();
        let path = raw
            .lines()
            .find_map(|l| l.strip_prefix("0::"))
            .unwrap_or("/");
        let uid = unsafe { getuid() };
        let (dir, kind) = resolve_scope(path, uid);
        // `memory.current` proves the memory controller is enabled on the
        // directory. A session or user manager without it cannot be measured,
        // so the user slice is the last resort.
        if kind == Scope::Login && dir.join("memory.current").exists() {
            let um = PathBuf::from(format!(
                "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
            ));
            let um = um.join("memory.current").exists().then_some(um);
            let (dirs, kind) = combine_scopes(dir, kind, um);
            return ScopeDir { dirs, kind };
        }
        if kind == Scope::UserManager && dir.join("memory.current").exists() {
            return ScopeDir {
                dirs: vec![dir],
                kind,
            };
        }
        ScopeDir {
            dirs: vec![PathBuf::from(format!(
                "/sys/fs/cgroup/user.slice/user-{uid}.slice"
            ))],
            kind: Scope::UserSlice,
        }
    })
}

/// The cgroups this session is measured from: its `session-N.scope`, the
/// systemd user manager that hosts the desktop (`GNOME`, `Plasma`), or both
/// when the compositor and the shell live in different halves. Falls back to
/// the user slice when neither exists (some greeters, containers).
#[cfg(target_os = "linux")]
pub fn session_cgroups() -> &'static [PathBuf] {
    &scope_dir().dirs
}

/// False only when we fell back to the user slice, which also contains other
/// sessions and unrelated processes.
#[cfg(target_os = "linux")]
pub fn cgroup_exact() -> bool {
    scope_dir().kind.exact()
}

/// Human name of the resolved scope, for `--check`.
#[cfg(target_os = "linux")]
pub fn cgroup_label() -> &'static str {
    cgroup_label_str(scope_dir().kind)
}

#[cfg(target_os = "linux")]
fn cgroup_label_str(kind: Scope) -> &'static str {
    match kind {
        Scope::Login => "login session scope",
        Scope::UserManager => "systemd user manager",
        Scope::LoginAndUserManager => "login session scope + systemd user manager",
        Scope::UserSlice => "user slice fallback",
    }
}

/// Stable machine-readable name for the resolved scope. Two runs measured on
/// different kinds of cgroup are not the same session measurement, even when
/// both are exact, so this travels in the JSON and `--compare` warns on it.
#[cfg(target_os = "linux")]
pub fn cgroup_kind() -> &'static str {
    cgroup_kind_str(scope_dir().kind)
}

#[cfg(target_os = "linux")]
fn cgroup_kind_str(kind: Scope) -> &'static str {
    match kind {
        Scope::Login => "login-session",
        Scope::UserManager => "user-manager",
        Scope::LoginAndUserManager => "login-session+user-manager",
        Scope::UserSlice => "user-slice",
    }
}

/// The measured cgroup paths as one printable string, for `--check` and JSON.
#[cfg(target_os = "linux")]
pub fn cgroup_paths() -> String {
    session_cgroups()
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Session CPU time summed over every measured cgroup.
#[cfg(target_os = "linux")]
pub fn session_cpu_usec() -> u64 {
    session_cgroups().iter().map(|d| cpu_usage_usec(d)).sum()
}

/// Every process in the measured cgroups. The subtrees can overlap (the login
/// scope and the user manager may both contain a PID), so deduplicate.
#[cfg(target_os = "linux")]
pub fn session_pids() -> Vec<u32> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for dir in session_cgroups() {
        for pid in pids_in_cgroup(dir) {
            if seen.insert(pid) {
                out.push(pid);
            }
        }
    }
    out
}

/// `memory.stat` summed over the measured cgroups.
#[cfg(target_os = "linux")]
pub fn session_mem_stat() -> MemStat {
    let mut out = MemStat::default();
    for dir in session_cgroups() {
        let m = mem_stat(dir);
        out.anon += m.anon;
        out.file += m.file;
        out.shmem += m.shmem;
        out.kernel += m.kernel;
        out.slab += m.slab;
        out.sock += m.sock;
    }
    out
}

/// `memory.current` summed over the measured cgroups.
#[cfg(target_os = "linux")]
pub fn session_memory_current_mib() -> f64 {
    session_cgroups()
        .iter()
        .map(|d| read_u64(d.join("memory.current").to_string_lossy().as_ref()).unwrap_or(0))
        .sum::<u64>() as f64
        / 1048576.0
}

/// `memory.swap.current` summed over the measured cgroups.
#[cfg(target_os = "linux")]
pub fn session_swap_current_mib() -> f64 {
    session_cgroups()
        .iter()
        .map(|d| read_u64(d.join("memory.swap.current").to_string_lossy().as_ref()).unwrap_or(0))
        .sum::<u64>() as f64
        / 1048576.0
}

/// Sum of the per-cgroup high-water marks. Each kernel peak is its own maximum,
/// so this is an upper bound on the union's peak, never a lower one.
#[cfg(target_os = "linux")]
pub fn session_memory_peak_mib() -> f64 {
    session_cgroups().iter().map(|d| memory_peak_mib(d)).sum()
}

/// True where the kernel records a resettable session memory high-water mark.
pub fn memory_peak_available() -> bool {
    cfg!(target_os = "linux")
}

#[cfg(target_os = "linux")]
pub fn cpu_usage_usec(dir: &Path) -> u64 {
    fs::read_to_string(dir.join("cpu.stat"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("usage_usec"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// One pass over `memory.stat` for every field we report. Reading the file once
/// per field was three reads of the same file per sample.
#[cfg(target_os = "linux")]
pub fn mem_stat(dir: &Path) -> MemStat {
    let mut out = MemStat::default();
    let Ok(s) = fs::read_to_string(dir.join("memory.stat")) else {
        return out;
    };
    for line in s.lines() {
        let mut it = line.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(v) = v.parse::<f64>() else { continue };
        let mib = v / 1048576.0;
        match k {
            "anon" => out.anon = mib,
            "file" => out.file = mib,
            "shmem" => out.shmem = mib,
            "kernel" => out.kernel = mib,
            "slab" => out.slab = mib,
            "sock" => out.sock = mib,
            _ => {}
        }
    }
    out
}

/// Session working set in bytes: the actual resident anonymous and shared
/// memory, without page cache. This is the cheap value the 25 ms peak sampler
/// polls, so it must not walk every process's mappings on FreeBSD.
#[cfg(target_os = "linux")]
pub fn session_working_set_bytes() -> u64 {
    let mut total = 0u64;
    for dir in session_cgroups() {
        if let Ok(text) = fs::read_to_string(dir.join("memory.stat")) {
            for line in text.lines() {
                let mut it = line.split_whitespace();
                let (Some(k), Some(v)) = (it.next(), it.next()) else {
                    continue;
                };
                if k == "anon" || k == "shmem" {
                    total += v.parse::<u64>().unwrap_or(0);
                }
            }
        }
    }
    total
}

/// Every process in the cgroup subtree, not just the ones attached directly to
/// its root. systemd keeps the session's processes in child cgroups
/// (`session.slice`, `app.slice`), so `user@<uid>.service/cgroup.procs` is
/// usually empty even though the whole desktop lives below it.
#[cfg(target_os = "linux")]
pub fn pids_in_cgroup(dir: &Path) -> Vec<u32> {
    let mut out = Vec::new();
    collect_pids(dir, 0, &mut out);
    out
}

#[cfg(target_os = "linux")]
fn collect_pids(dir: &Path, depth: u32, out: &mut Vec<u32>) {
    // User hierarchies are shallow; the cap only stops a symlink loop.
    if depth > 32 {
        return;
    }
    if let Ok(s) = fs::read_to_string(dir.join("cgroup.procs")) {
        out.extend(s.split_whitespace().filter_map(|p| p.parse::<u32>().ok()));
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let path = e.path();
        if path.is_dir() {
            collect_pids(&path, depth + 1, out);
        }
    }
}

/// The kernel's own high-water mark for the session, in MiB. It is only
/// resettable by root, so it is reported as "since login" and never as the peak
/// of a single run.
#[cfg(target_os = "linux")]
pub fn memory_peak_mib(dir: &Path) -> f64 {
    read_u64(dir.join("memory.peak").to_string_lossy().as_ref()).unwrap_or(0) as f64 / 1048576.0
}

// ------------------------------------------------------------------ proc ---

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Default)]
pub struct Stat {
    pub ppid: u32,
}

/// `/proc/<pid>/stat`'s parent field. The command name may contain spaces and
/// parentheses, so the split has to go through the last `)`.
#[cfg(target_os = "linux")]
pub fn stat(pid: u32) -> Option<Stat> {
    let s = read(&format!("/proc/{pid}/stat"))?;
    let close = s.rfind(')')?;
    let ppid = s[close + 1..].split_whitespace().nth(1)?.parse().ok()?;
    Some(Stat { ppid })
}

#[cfg(target_os = "linux")]
pub fn comm(pid: u32) -> Option<String> {
    read(&format!("/proc/{pid}/comm"))
}

/// Full command line with NUL separators turned into spaces. `comm` is capped
/// at 15 bytes, so a shell like `xdg-desktop-portal-gnome` needs this to be
/// identified reliably.
#[cfg(target_os = "linux")]
pub fn cmdline(pid: u32) -> String {
    read(&format!("/proc/{pid}/cmdline"))
        .unwrap_or_default()
        .replace('\0', " ")
        .trim()
        .to_string()
}

/// Human-readable process name. `comm` is capped at 15 bytes, so a long name
/// arrives truncated (`xdg-desktop-por`); when that happens the basename of
/// `argv[0]` is more informative. It is only a label: matching still checks
/// both `comm` and the command line.
pub fn display_name(pid: u32) -> Option<String> {
    let comm = comm(pid)?;
    if comm.len() < 15 {
        return Some(comm);
    }
    let cmd = cmdline(pid);
    let base = cmd
        .split_whitespace()
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("");
    Some(if base.is_empty() {
        comm
    } else {
        base.to_string()
    })
}

#[derive(Clone, Debug, Default)]
pub struct Task {
    pub tid: u32,
    pub comm: String,
    /// CPU time in nanoseconds (`schedstat` on Linux; FreeBSD `ki_rusage`
    /// microseconds scaled to nanoseconds)
    pub ns: u64,
}

/// Every thread of a process with its CPU time, busiest first. `schedstat` is
/// per-thread, so the process total is the sum over `/proc/<pid>/task/*`.
#[cfg(target_os = "linux")]
pub fn tasks(pid: u32) -> Vec<Task> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return out;
    };
    for e in rd.flatten() {
        let Some(tid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let ns = read(&format!("/proc/{pid}/task/{tid}/schedstat"))
            .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
            .unwrap_or(0);
        let comm = read(&format!("/proc/{pid}/task/{tid}/comm")).unwrap_or_default();
        out.push(Task { tid, comm, ns });
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.ns));
    out
}

/// Process CPU time in nanoseconds.
///
/// Linux sums `schedstat` over the process's threads; FreeBSD uses the
/// process's aggregate `ki_rusage`, which includes exited threads.
#[cfg(target_os = "linux")]
pub fn cpu_ns(pid: u32) -> u64 {
    tasks(pid).iter().map(|t| t.ns).sum()
}

#[cfg(target_os = "freebsd")]
pub fn cpu_ns(pid: u32) -> u64 {
    cpu_time_ns(pid).unwrap_or(0)
}

/// Compositor CPU window counter paired with a task snapshot.
///
/// Linux sums the per-thread `schedstat` snapshot already read for
/// `thread_shares`; FreeBSD reads the process's aggregate `ki_rusage`, while
/// `tasks` stays the live-thread list used for thread shares.
#[cfg(target_os = "linux")]
pub fn process_cpu_ns(_pid: u32, tasks: &[Task]) -> u64 {
    tasks.iter().map(|t| t.ns).sum()
}

#[cfg(target_os = "freebsd")]
pub fn process_cpu_ns(pid: u32, _tasks: &[Task]) -> u64 {
    cpu_ns(pid)
}

/// Proportional set size of one process, in KiB.
#[cfg(target_os = "linux")]
pub fn pss_kb(pid: u32) -> u64 {
    read(&format!("/proc/{pid}/smaps_rollup"))
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Pss:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// Resident memory of every process on the machine, grouped by command name and
/// sorted largest first, in MiB.
///
/// `VmRSS` in `/proc/<pid>/status` is readable for other users' processes too,
/// unlike `smaps_rollup`, so the snapshot also covers daemons the session did not
/// start. Threads share their process's resident set, so the sum runs over
/// processes; the sum over *names* is what turns a dozen WebKit children into one
/// bar per application instead of a dozen.
#[cfg(target_os = "linux")]
pub fn ram_by_name() -> Vec<(String, f64)> {
    let mut by_name: HashMap<String, f64> = HashMap::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    for entry in rd.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(kb) = read(&format!("/proc/{pid}/status")).and_then(|s| vm_rss_kb(&s)) else {
            continue;
        };
        if kb == 0 {
            continue;
        }
        let name = comm(pid).unwrap_or_else(|| format!("pid {pid}"));
        *by_name.entry(name).or_insert(0.0) += kb as f64 / 1024.0;
    }
    let mut out: Vec<(String, f64)> = by_name.into_iter().collect();
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out
}

#[cfg(target_os = "linux")]
fn vm_rss_kb(status: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// PSS of a process and all its descendants, in KiB. One pass over `/proc`
/// builds the parent map instead of re-scanning it for every node.
#[cfg(target_os = "linux")]
pub fn pss_tree(pid: u32) -> (u64, Vec<u32>) {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(p) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let ppid = stat(p).map(|s| s.ppid);
            if let Some(ppid) = ppid {
                children.entry(ppid).or_default().push(p);
            }
        }
    }
    let mut total = 0;
    let mut seen = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = vec![pid];
    while let Some(p) = queue.pop() {
        if !visited.insert(p) {
            continue;
        }
        seen.push(p);
        total += pss_kb(p);
        if let Some(kids) = children.get(&p) {
            queue.extend(kids);
        }
    }
    (total, seen)
}

/// Context switches and thread count from one read of `/proc/<pid>/status`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcStatus {
    pub wakeups: u64,
    pub threads: u32,
}

#[cfg(target_os = "linux")]
pub fn status(pid: u32) -> ProcStatus {
    parse_status(&read(&format!("/proc/{pid}/status")).unwrap_or_default())
}

#[cfg(target_os = "linux")]
fn parse_status(s: &str) -> ProcStatus {
    let mut out = ProcStatus::default();
    for line in s.lines() {
        if line.starts_with("voluntary_ctxt_switches")
            || line.starts_with("nonvoluntary_ctxt_switches")
        {
            if let Some(v) = line
                .split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
            {
                out.wakeups += v;
            }
        } else if line.starts_with("Threads:") {
            out.threads = line
                .split_whitespace()
                .nth(1)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
    }
    out
}

/// Context switches for the whole process, not just the thread-group leader.
///
/// `/proc/<pid>/status` prints only the leader's counters. Every other thread
/// has its own status file, and on a compositor the worker threads often do most
/// of the waking, so summing the leader alone undercounts by a large factor.
#[cfg(target_os = "linux")]
pub fn process_wakeups(pid: u32) -> u64 {
    wakeups_in_task_dir(Path::new(&format!("/proc/{pid}/task")))
}

/// Sum the wakeup counters in one `task/` directory. Split out so the summing
/// rule can be tested without racing threads entering and leaving the test
/// process: a thread that exits takes its counter with it.
#[cfg(target_os = "linux")]
fn wakeups_in_task_dir(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .filter_map(|e| {
            let tid = e.file_name().to_str()?.parse::<u32>().ok()?;
            let s = read(&format!("{}/{tid}/status", dir.display()))?;
            Some(parse_status(&s).wakeups)
        })
        .sum()
}

/// CPU time of one process in nanoseconds, from `utime + stime` in
/// `/proc/<pid>/stat`. Coarser than `schedstat` (10 ms ticks) but one file per
/// process, which is what a whole-`/proc` attribution pass needs.
#[cfg(target_os = "linux")]
pub fn cpu_time_ns(pid: u32) -> Option<u64> {
    let s = read(&format!("/proc/{pid}/stat"))?;
    let close = s.rfind(')')?;
    let mut it = s[close + 1..].split_whitespace();
    let utime: u64 = it.nth(11)?.parse().ok()?;
    let stime: u64 = it.next()?.parse().ok()?;
    Some((utime + stime) * 1_000_000_000 / clock_ticks())
}

#[cfg(target_os = "linux")]
fn clock_ticks() -> u64 {
    static TICKS: OnceLock<u64> = OnceLock::new();
    *TICKS.get_or_init(|| {
        extern "C" {
            fn sysconf(name: i32) -> i64;
        }
        const SC_CLK_TCK: i32 = 2;
        let v = unsafe { sysconf(SC_CLK_TCK) };
        if v > 0 {
            v as u64
        } else {
            100
        }
    })
}

/// The session's CPU counters at one instant: the cgroup total plus per-process
/// `utime + stime`, so a run can name what used the CPU besides the compositor.
#[derive(Clone, Debug, Default)]
pub struct CpuSnapshot {
    pub total_usec: u64,
    /// (pid, comm, CPU ns) for every process in the measured cgroups
    pub procs: Vec<(u32, String, u64)>,
}

/// Per-process `utime + stime` for every measured cgroup, without re-reading the
/// cgroup total. Used when the total comes from a different, tighter instant.
#[cfg(target_os = "linux")]
pub fn cpu_procs() -> Vec<(u32, String, u64)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for dir in session_cgroups() {
        for pid in pids_in_cgroup(dir) {
            if !seen.insert(pid) {
                continue;
            }
            let Some(ns) = cpu_time_ns(pid) else { continue };
            let name = comm(pid).unwrap_or_else(|| format!("pid {pid}"));
            out.push((pid, name, ns));
        }
    }
    out
}

// ------------------------------------------------------------------- gpu ---

/// GPU busy counters for one DRM client, split by engine. A client can run work
/// on render, copy and video engines in the same window; collapsing them to one
/// scalar silently reports only the busiest engine.
#[derive(Clone, Debug, Default)]
pub struct GpuClient {
    /// absolute GPU nanoseconds per engine (amdgpu/i915 `drm-engine-*`)
    pub engine_ns: BTreeMap<String, u64>,
    /// busy cycles per engine (`drm-cycles-*`)
    pub cycles: BTreeMap<String, u64>,
    /// total cycles per engine (`drm-total-cycles-*`)
    pub total_cycles: BTreeMap<String, u64>,
}

/// Per-client GPU counters from `/proc/<pid>/fdinfo`. No root needed: the
/// driver exposes them to the process owner.
#[derive(Clone, Debug, Default)]
pub struct Gpu {
    /// drm-client-id -> per-engine counters
    pub clients: HashMap<u64, GpuClient>,
    /// bytes held by this process's clients, shared buffers included
    pub resident: u64,
    /// the part of `resident` that is not marked shared, i.e. what this process
    /// alone holds. For a compositor that is its own framebuffers and textures,
    /// without the clients' buffers it imported.
    pub private: u64,
}

impl Gpu {
    pub fn available(&self) -> bool {
        !self.clients.is_empty()
    }
}

/// Leading number of a `key:\t<number> [unit]` value. The kernel prints units
/// on some keys (`126584 KiB`, `1234 ns`) and not on others.
#[cfg(target_os = "linux")]
fn parse_num(v: &str) -> Option<u64> {
    v.split_whitespace().next()?.parse().ok()
}

/// Memory counters carry a unit and it is not always the same one:
/// `drm-resident-gtt: 126584 KiB` next to `drm-shared-gtt: 48 MiB`.
#[cfg(target_os = "linux")]
fn parse_bytes(v: &str) -> Option<u64> {
    let mut it = v.split_whitespace();
    let n: f64 = it.next()?.parse().ok()?;
    let mult = match it.next().unwrap_or("KiB") {
        "B" => 1.0,
        "MiB" => 1048576.0,
        "GiB" => 1073741824.0,
        _ => 1024.0, // KiB, and the documented default for these keys
    };
    Some((n * mult) as u64)
}

/// Several fds can point at the same DRM client and report identical counters,
/// so values are merged per client id (max per engine), never summed.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FdInfo {
    id: u64,
    cycles: BTreeMap<String, u64>,
    total_cycles: BTreeMap<String, u64>,
    engine_ns: BTreeMap<String, u64>,
    held: u64,
    shared: u64,
}

/// One fdinfo file. Several fds can point at the same DRM client and report
/// identical counters, so callers merge per `id` (max), never sum.
#[cfg(target_os = "linux")]
fn parse_fdinfo(text: &str) -> Option<FdInfo> {
    let mut id = None;
    let mut out = FdInfo::default();
    let mut resident_only = 0;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if k == "drm-client-id" {
            id = parse_num(v);
            continue;
        }
        // i915/amdgpu: absolute GPU nanoseconds for this client. Capacity keys
        // carry a ring count, not a duration; treating them as nanoseconds
        // invents GPU time out of nowhere.
        if let Some(engine) = k.strip_prefix("drm-engine-") {
            if engine.starts_with("capacity-") {
                continue;
            }
            if let Some(n) = parse_num(v) {
                insert_max(&mut out.engine_ns, engine, n);
            }
            continue;
        }
        // xe/i915: cycle counters, only meaningful as a ratio
        if let Some(engine) = k.strip_prefix("drm-total-cycles-") {
            if let Some(n) = parse_num(v) {
                insert_max(&mut out.total_cycles, engine, n);
            }
            continue;
        }
        if let Some(engine) = k.strip_prefix("drm-cycles-") {
            if let Some(n) = parse_num(v) {
                insert_max(&mut out.cycles, engine, n);
            }
            continue;
        }
        if k.starts_with("drm-shared-") || k.starts_with("drm-memory-shared") {
            if let Some(n) = parse_bytes(v) {
                out.shared += n;
            }
            continue;
        }
        // `drm-total-*` and `drm-resident-*` describe the same buffers; count
        // one family, never both.
        if k.starts_with("drm-total-") || k.starts_with("drm-memory-") {
            if let Some(n) = parse_bytes(v) {
                out.held += n;
            }
        } else if k.starts_with("drm-resident-") {
            if let Some(n) = parse_bytes(v) {
                resident_only += n;
            }
        }
    }
    if out.held == 0 {
        out.held = resident_only;
    }
    out.id = id?;
    Some(out)
}

#[cfg(target_os = "linux")]
fn insert_max(map: &mut BTreeMap<String, u64>, key: &str, value: u64) {
    let slot = map.entry(key.to_string()).or_default();
    *slot = (*slot).max(value);
}

#[cfg(target_os = "linux")]
fn merge_maps(dst: &mut BTreeMap<String, u64>, src: &BTreeMap<String, u64>) {
    for (key, value) in src {
        let slot = dst.entry(key.clone()).or_default();
        *slot = (*slot).max(*value);
    }
}

/// Merge one fd's view of a client into the per-client record. The same client
/// can be visible through several fds; the counters are identical, so `max` per
/// engine keeps them from being counted twice.
#[cfg(target_os = "linux")]
fn merge_fdinfo(per_client: &mut HashMap<u64, FdInfo>, info: FdInfo) {
    let entry = per_client.entry(info.id).or_default();
    merge_maps(&mut entry.cycles, &info.cycles);
    merge_maps(&mut entry.total_cycles, &info.total_cycles);
    merge_maps(&mut entry.engine_ns, &info.engine_ns);
    entry.held = entry.held.max(info.held);
    entry.shared = entry.shared.max(info.shared);
}

#[cfg(target_os = "linux")]
pub fn gpu(pid: u32) -> Gpu {
    let mut out = Gpu::default();
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/fdinfo")) else {
        return out;
    };
    let mut per_client: HashMap<u64, FdInfo> = HashMap::new();
    for e in rd.flatten() {
        let Ok(s) = fs::read_to_string(e.path()) else {
            continue;
        };
        let Some(info) = parse_fdinfo(&s) else {
            continue;
        };
        merge_fdinfo(&mut per_client, info);
    }
    for (id, c) in per_client {
        out.clients.insert(
            id,
            GpuClient {
                engine_ns: c.engine_ns,
                cycles: c.cycles,
                total_cycles: c.total_cycles,
            },
        );
        out.resident += c.held;
        out.private += c.held.saturating_sub(c.shared);
    }
    out
}

#[derive(Clone, Copy, Debug, Default)]
pub struct GpuCost {
    /// estimated GPU time attributable to these clients, in seconds
    pub busy_s: f64,
}

/// GPU time between two samples, summed over engines and clients.
///
/// Absolute `drm-engine-*` nanoseconds are preferred. When a driver only exposes
/// cycle counters, the unit-free `busy / total` ratio is scaled by wall time for
/// each engine separately. GPUs can overlap engines, so the result can exceed
/// the wall-clock window; that is the point of keeping them apart.
pub fn gpu_cost(a: &Gpu, b: &Gpu, elapsed_s: f64) -> Option<GpuCost> {
    if !b.available() || elapsed_s <= 0.0 {
        return None;
    }
    let mut busy = 0.0;
    let mut any = false;
    for (id, client) in &b.clients {
        let Some(previous) = a.clients.get(id) else {
            continue;
        };
        let mut absolute: HashSet<&str> = HashSet::new();
        for (engine, ns) in &client.engine_ns {
            let Some(prev) = previous.engine_ns.get(engine) else {
                continue;
            };
            let delta = ns.saturating_sub(*prev);
            if delta > 0 {
                busy += delta as f64 / 1e9;
                any = true;
                absolute.insert(engine);
            }
        }
        for (engine, cycles) in &client.cycles {
            if absolute.contains(engine.as_str()) {
                continue;
            }
            let (Some(prev_cycles), Some(total), Some(prev_total)) = (
                previous.cycles.get(engine),
                client.total_cycles.get(engine),
                previous.total_cycles.get(engine),
            ) else {
                continue;
            };
            let dc = cycles.saturating_sub(*prev_cycles);
            let dt = total.saturating_sub(*prev_total);
            if dt > 0 {
                busy += dc as f64 / dt as f64 * elapsed_s;
                any = true;
            }
        }
    }
    any.then_some(GpuCost { busy_s: busy })
}

// ----------------------------------------------------------- compositor ----

#[derive(Clone, Debug)]
pub struct Compositor {
    pub pid: u32,
    pub name: String,
    pub source: &'static str,
}

pub const KNOWN: &[&str] = &[
    "cosmic-comp",
    "gnome-shell",
    "labwc",
    "Hyprland",
    "hyprland",
    "niri",
    "sway",
    "kwin_wayland",
    "weston",
    "wayfire",
    "river",
    "dwl",
    "miracle-wm",
    "gamescope",
];

/// The compositor serving `WAYLAND_DISPLAY`: the process holding the *listening*
/// socket. Connected client sockets have different inodes, so this is unique.
pub fn compositor() -> Option<Compositor> {
    socket_compositor().or_else(name_compositor)
}

/// True where per-client GPU counters can be read. Linux exposes them in
/// `/proc/<pid>/fdinfo`; FreeBSD has no equivalent, so GPU time/cost is
/// unavailable rather than zero.
pub fn gpu_counters_available() -> bool {
    cfg!(target_os = "linux")
}

#[cfg(target_os = "linux")]
fn socket_inode() -> Option<u64> {
    let name = std::env::var("WAYLAND_DISPLAY").ok()?;
    let path = if name.starts_with('/') {
        PathBuf::from(&name)
    } else {
        let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
        PathBuf::from(dir).join(&name)
    };
    // The kernel inode of a unix socket differs from the inode of its path in
    // the filesystem, so look the path up in /proc/net/unix.
    let table = fs::read_to_string("/proc/net/unix").ok()?;
    let want = path.to_string_lossy();
    table.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let _ = it.next()?;
        let _ = it.next()?;
        let _ = it.next()?;
        let _ = it.next()?;
        let _ = it.next()?;
        let _ = it.next()?;
        let inode: u64 = it.next()?.parse().ok()?;
        let shown = it.next()?;
        (shown == want).then_some(inode)
    })
}

/// The desktop a compositor process belongs to. `comm` is the kernel's
/// 15-character name, and for GNOME it is the shell: mutter is a library inside
/// it, so `gnome-shell` is the process and "GNOME" is the desktop.
pub fn desktop_of(comm: &str) -> Option<&'static str> {
    Some(match comm {
        "gnome-shell" => "GNOME",
        "kwin_wayland" => "KDE Plasma",
        "cosmic-comp" => "COSMIC",
        "Hyprland" | "hyprland" => "Hyprland",
        "miracle-wm" => "Miracle WM",
        "labwc" => "labwc",
        "sway" => "sway",
        "niri" => "niri",
        "weston" => "Weston",
        "wayfire" => "Wayfire",
        "river" => "river",
        "dwl" => "dwl",
        "gamescope" => "gamescope",
        _ => return None,
    })
}

/// Session identity: what the desktop actually is, and what the environment
/// claims it is.
#[derive(Clone, Debug, Default)]
pub struct Desktop {
    /// what this run should be called: "GNOME", "KDE Plasma", "labwc", …
    pub name: String,
    /// the raw `XDG_CURRENT_DESKTOP`, kept for provenance
    pub env: String,
    /// the desktop derived from the process holding the socket, if known
    pub detected: Option<&'static str>,
}

impl Desktop {
    /// The environment names a different desktop than the socket owner. GNOME
    /// Shell runs as a systemd user service, so it inherits the user manager's
    /// environment: a GNOME session entered from COSMIC can still say
    /// `cosmic-comp-traffic:COSMIC` in every one of its processes.
    pub fn mismatch(&self) -> bool {
        match self.detected {
            Some(d) => !self.env.is_empty() && !env_names(&self.env, d),
            None => false,
        }
    }
}

/// `XDG_CURRENT_DESKTOP` names the desktop the run belongs to: "ubuntu:GNOME"
/// and "labwc:wlroots" do, and "cosmic-comp-traffic:COSMIC" does not when the
/// socket belongs to GNOME Shell. The environment wins when it is consistent,
/// because it carries the session flavour; the process wins when it is not.
pub fn desktop(comp: Option<&Compositor>) -> Desktop {
    let env = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let detected = comp.and_then(|c| desktop_of(&c.name));
    let name = match detected {
        Some(d) if env.is_empty() || !env_names(&env, d) => d.to_string(),
        _ if !env.is_empty() => env.clone(),
        _ => "unknown".into(),
    };
    Desktop {
        name,
        env,
        detected,
    }
}

fn env_names(env: &str, desktop: &str) -> bool {
    let want = desktop.to_ascii_lowercase();
    env.split(':').any(|s| {
        let s = s.trim().to_ascii_lowercase();
        !s.is_empty() && (want.contains(&s) || s.contains(&want))
    })
}

#[cfg(target_os = "linux")]
fn socket_compositor() -> Option<Compositor> {
    let inode = socket_inode()?;
    let needle = format!("socket:[{inode}]");
    let rd = fs::read_dir("/proc").ok()?;
    let mut candidates = Vec::new();
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if fs::read_link(fd.path())
                .ok()
                .map(|p| p.to_string_lossy() == needle.as_str())
                == Some(true)
            {
                candidates.push(Compositor {
                    pid,
                    name: comm(pid).unwrap_or_else(|| format!("pid {pid}")),
                    source: "socket",
                });
                break;
            }
        }
    }
    // Several processes can hold a duplicate of the listening fd (a wrapper,
    // a child, a socket-activated helper). `readdir` order is arbitrary, so
    // prefer a process whose name is a known compositor, then the lowest PID.
    candidates.sort_by_key(|c| (!KNOWN.contains(&c.name.as_str()), c.pid));
    candidates.into_iter().next()
}

/// Fallback for compositors that hand out a display socket we cannot resolve:
/// oldest known name inside the measured cgroups.
fn name_compositor() -> Option<Compositor> {
    let mut best: Option<(u32, String)> = None;
    for pid in session_pids() {
        let Some(name) = comm(pid) else { continue };
        if KNOWN.contains(&name.as_str()) && best.as_ref().map(|(p, _)| pid < *p).unwrap_or(true) {
            best = Some((pid, name));
        }
    }
    best.map(|(pid, name)| Compositor {
        pid,
        name,
        source: "comm",
    })
}

/// `<binary> --version`, first line. Every compositor here exits immediately,
/// but one that ignores the flag would start a nested session and never
/// return, so the child is killed after two seconds instead of blocking the
/// window that is about to open.
///
/// The window and the run both ask for the same line, so the answer is cached:
/// spawning a compositor binary twice per start is unnecessary.
pub fn compositor_version(name: &str) -> Option<String> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(c) = cache.lock() {
        if let Some(v) = c.get(name) {
            return v.clone();
        }
    }
    let version = compositor_version_uncached(name);
    if let Ok(mut c) = cache.lock() {
        c.insert(name.to_string(), version.clone());
    }
    version
}

fn compositor_version_uncached(name: &str) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new(name)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout while the child runs: a binary that writes more than a pipe
    // buffer before exiting would block on write and be killed as "hung".
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let ok = stdout.read_to_string(&mut text).is_ok();
        let _ = tx.send(if ok { text } else { String::new() });
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // The child has exited, so the reader sees EOF unless a grandchild kept
    // the pipe open; do not wait forever for that either.
    let text = rx
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or_default();
    let line = text
        .lines()
        .next()
        .map(str::trim)
        .filter(|l| !l.is_empty())?;
    Some(line.chars().take(80).collect())
}

/// The software that implements the Wayland protocol in a session, as opposed
/// to the process that happens to host it: Mutter is a library inside
/// `gnome-shell`, and KWin is the compositor in a Plasma session. Names that
/// are already the implementation (sway, niri, labwc, …) pass through.
pub fn compositor_impl(comm: &str) -> &str {
    match comm {
        "gnome-shell" => "Mutter",
        "kwin_wayland" => "KWin",
        other => other,
    }
}

/// The release inside a `<binary> --version` line: "sway version 1.11" and
/// "GNOME Shell 51.1" yield "1.11" and "51.1". A line with no dotted number
/// yields `None` rather than a stray integer from a build banner. Mutter is a
/// library inside `gnome-shell` and shares its release, so the shell's line is
/// mutter's version too.
pub fn version_token(line: &str) -> Option<String> {
    line.split_whitespace().find_map(|raw| {
        let t = raw.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
        let t = t.trim_end_matches('.');
        let dotted = t.contains('.')
            && t.chars().all(|c| c.is_ascii_digit() || c == '.')
            && t.split('.').all(|p| !p.is_empty());
        dotted.then(|| t.to_string())
    })
}

/// Short hash of the compositor's configuration, so "labwc" and "labwc with
/// blur and 1.75x scaling" do not end up in the same median.
pub fn config_hash(name: &str) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let config = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&home).join(".config"));
    let candidates: &[&str] = match name {
        "labwc" => &["labwc"],
        "Hyprland" | "hyprland" => &["hypr"],
        "niri" => &["niri"],
        "sway" => &["sway"],
        "kwin_wayland" => &["kwinrc", "kwinrulesrc"],
        "wayfire" => &["wayfire.ini"],
        _ => &[],
    };
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for c in candidates {
        let base = config.join(c);
        if base.is_dir() {
            collect_files(&base, 0, &mut entries);
        } else if base.is_file() {
            if let Ok(bytes) = fs::read(&base) {
                entries.push((c.to_string(), bytes));
            }
        }
    }
    if entries.is_empty() {
        return None;
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (name, bytes) in &entries {
        for b in name.as_bytes().iter().chain(bytes.iter()) {
            h ^= *b as u64;
            h = h.wrapping_mul(0x1000_0000_01b3);
        }
    }
    // Keep FNV (deterministic across Rust versions) but use all 64 bits: the
    // old XOR-fold to 32 bits made collisions plausible between config variants.
    Some(format!("{h:016x}"))
}

fn collect_files(dir: &Path, depth: u32, out: &mut Vec<(String, Vec<u8>)>) {
    if depth > 2 || out.len() > 64 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let path = e.path();
        if path.is_dir() {
            collect_files(&path, depth + 1, out);
        } else if let Ok(bytes) = fs::read(&path) {
            if bytes.len() < 512 * 1024 {
                out.push((path.to_string_lossy().into_owned(), bytes));
            }
        }
    }
}

extern "C" {
    #[cfg(target_os = "linux")]
    fn getuid() -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn stat_of_this_process_parses() {
        let s = stat(std::process::id()).expect("own stat");
        assert!(s.ppid > 0, "ppid");
    }

    #[test]
    fn the_ram_snapshot_is_sorted_and_contains_this_process() {
        let items = ram_by_name();
        assert!(!items.is_empty(), "no process had a resident set");
        assert!(
            items.windows(2).all(|w| w[0].1 >= w[1].1),
            "grouped snapshot is not sorted: {:?}",
            &items[..items.len().min(5)]
        );
        let me = comm(std::process::id()).expect("own comm");
        let mine = items
            .iter()
            .find(|(name, _)| *name == me)
            .unwrap_or_else(|| panic!("{me} missing from the snapshot"));
        assert!(mine.1 > 0.0, "{me} has no resident set");
    }

    #[test]
    fn cpu_ns_is_at_least_the_busiest_thread() {
        let pid = std::process::id();
        let tasks = tasks(pid);
        let all: u64 = tasks.iter().map(|t| t.ns).sum();
        let busiest = tasks.first().map(|t| t.ns).unwrap_or(0);
        assert!(all >= busiest);
        assert!(
            all > 0,
            "schedstat should be readable: pid {pid} tasks {tasks:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn session_cgroups_exist_on_linux() {
        let dirs = session_cgroups();
        // Containers and CI runners have a cgroup hierarchy but no login
        // session scope: nothing to assert, so skip rather than fail.
        if !dirs.iter().any(|d| d.join("memory.current").exists()) {
            eprintln!("skipping: no measured cgroup has memory.current");
            return;
        }
        for dir in dirs {
            assert!(
                dir.join("memory.current").exists(),
                "{} has no memory.current",
                dir.display()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_app_scope_resolves_to_the_user_manager() {
        // The cgroup of a terminal opened from GNOME Shell: no session scope,
        // the whole desktop lives under user@1000.service.
        let (dir, kind) = resolve_scope(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-Alacritty-8103.scope",
            1000,
        );
        assert_eq!(kind, Scope::UserManager);
        assert_eq!(
            dir,
            Path::new("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_login_session_scope_resolves_to_itself() {
        let (dir, kind) = resolve_scope("/user.slice/user-1000.slice/session-2.scope", 1000);
        assert_eq!(kind, Scope::Login);
        assert_eq!(
            dir,
            Path::new("/sys/fs/cgroup/user.slice/user-1000.slice/session-2.scope")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_login_scope_and_the_user_manager_are_measured_together() {
        // labwc from logind, Noctalia from `noctalia.service`: measuring only
        // the login scope would miss the panel entirely.
        let (dirs, kind) = combine_scopes(
            PathBuf::from("/sys/fs/cgroup/user.slice/user-1000.slice/session-7.scope"),
            Scope::Login,
            Some(PathBuf::from(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service",
            )),
        );
        assert_eq!(kind, Scope::LoginAndUserManager);
        assert_eq!(dirs.len(), 2);
        assert!(cgroup_kind_str(kind).contains("login-session"));
        assert!(cgroup_label_str(kind).contains("user manager"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn one_scope_is_not_duplicated() {
        let (dirs, kind) = combine_scopes(
            PathBuf::from("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service"),
            Scope::UserManager,
            Some(PathBuf::from(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service",
            )),
        );
        assert_eq!(kind, Scope::UserManager);
        assert_eq!(dirs.len(), 1);
        // The same rule must hold for a login scope that equals the manager
        // path only in a test: nothing is added twice.
        let (dirs, kind) = combine_scopes(
            PathBuf::from("/sys/fs/cgroup/user.slice/user-1000.slice/session-7.scope"),
            Scope::Login,
            None,
        );
        assert_eq!(kind, Scope::Login);
        assert_eq!(dirs.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_desktop_user_service_resolves_to_its_manager() {
        // GNOME Shell is a user service, so the compositor's own cgroup is not
        // enough to tell which login session it belongs to either.
        let (dir, kind) = resolve_scope(
            "/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@user.service",
            1000,
        );
        assert_eq!(kind, Scope::UserManager);
        assert_eq!(
            dir,
            Path::new("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_path_without_a_session_falls_back_to_the_user_slice() {
        let (dir, kind) = resolve_scope("/docker/abc123", 1000);
        assert_eq!(kind, Scope::UserSlice);
        assert_eq!(dir, Path::new("/sys/fs/cgroup/user.slice/user-1000.slice"));
        assert!(!kind.exact());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pids_in_cgroup_walks_child_cgroups() {
        // systemd keeps the session's processes in session.slice and app.slice,
        // so the root's cgroup.procs is usually empty.
        let root = std::env::temp_dir().join(format!("wcb-cgroup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("app.slice/app-gnome-Terminal.scope")).unwrap();
        fs::create_dir_all(root.join("session.slice")).unwrap();
        fs::write(root.join("cgroup.procs"), "").unwrap();
        fs::write(
            root.join("app.slice/app-gnome-Terminal.scope/cgroup.procs"),
            "12\n34\n",
        )
        .unwrap();
        fs::write(root.join("session.slice/cgroup.procs"), "56\n").unwrap();
        let mut pids = pids_in_cgroup(&root);
        pids.sort_unstable();
        assert_eq!(pids, vec![12, 34, 56]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pids_in_the_measured_cgroups_include_this_process() {
        let pids = session_pids();
        if pids.is_empty() {
            eprintln!("skipping: the measured cgroups have no nested processes");
            return;
        }
        assert!(
            pids.contains(&std::process::id()),
            "own pid {} missing from the measured cgroups",
            std::process::id()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn memory_units_are_honoured() {
        assert_eq!(parse_bytes("126584 KiB"), Some(126_584 * 1024));
        assert_eq!(parse_bytes("48 MiB"), Some(48 * 1_048_576));
        assert_eq!(parse_bytes("0 KiB"), Some(0));
        assert_eq!(parse_num("1234 ns"), Some(1234));
        assert_eq!(parse_num("2139146141780"), Some(2_139_146_141_780));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fdinfo_reports_held_and_shared_without_double_counting() {
        // Real layout from an Xe GPU: total and resident describe the same
        // buffers, and the shared part is a subset.
        let text = "\
drm-driver:\txe
drm-client-id:\t5218
drm-pdev:\t0000:00:02.0
drm-total-system:\t0
drm-shared-system:\t0
drm-resident-system:\t0
drm-total-gtt:\t126584 KiB
drm-shared-gtt:\t48 MiB
drm-resident-gtt:\t126584 KiB
drm-cycles-rcs:\t1589032
drm-total-cycles-rcs:\t2139146184137
";
        let info = parse_fdinfo(text).expect("fdinfo");
        assert_eq!(info.id, 5218);
        assert_eq!(info.held, 126_584 * 1024, "total-gtt, counted once");
        assert_eq!(info.shared, 48 * 1_048_576);
        assert_eq!(info.cycles.get("rcs"), Some(&1_589_032));
        assert_eq!(info.total_cycles.get("rcs"), Some(&2_139_146_184_137));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fdinfo_without_a_client_id_is_ignored() {
        assert!(parse_fdinfo("pos:\t0\nflags:\t02\n").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gpu_engines_are_kept_separate() {
        // Real Xe layout: render, copy and video counters in one fd.
        let text = "\
drm-client-id:\t7
drm-cycles-rcs:\t100
drm-total-cycles-rcs:\t1000
drm-cycles-bcs:\t50
drm-total-cycles-bcs:\t500
drm-engine-gfx:\t9000000000
drm-engine-capacity-gfx:\t1
";
        let info = parse_fdinfo(text).expect("fdinfo");
        assert_eq!(info.cycles.get("rcs"), Some(&100));
        assert_eq!(info.cycles.get("bcs"), Some(&50));
        assert_eq!(info.total_cycles.get("bcs"), Some(&500));
        assert_eq!(info.engine_ns.get("gfx"), Some(&9_000_000_000));
        assert_eq!(info.engine_ns.len(), 1, "engine capacity is not a duration");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn duplicate_fds_merge_per_client_with_max_not_sum() {
        let mut per_client = HashMap::new();
        let first = FdInfo {
            id: 9,
            cycles: BTreeMap::from([("rcs".into(), 100), ("bcs".into(), 10)]),
            total_cycles: BTreeMap::from([("rcs".into(), 1000), ("bcs".into(), 100)]),
            engine_ns: BTreeMap::from([("gfx".into(), 500)]),
            held: 1024,
            shared: 0,
        };
        let second = FdInfo {
            id: 9,
            cycles: BTreeMap::from([("rcs".into(), 200), ("bcs".into(), 5)]),
            total_cycles: BTreeMap::from([("rcs".into(), 2000), ("bcs".into(), 100)]),
            engine_ns: BTreeMap::from([("gfx".into(), 900)]),
            held: 2048,
            shared: 512,
        };
        merge_fdinfo(&mut per_client, first);
        merge_fdinfo(&mut per_client, second);
        let merged = &per_client[&9];
        assert_eq!(merged.cycles.get("rcs"), Some(&200));
        assert_eq!(merged.cycles.get("bcs"), Some(&10));
        assert_eq!(merged.engine_ns.get("gfx"), Some(&900));
        assert_eq!(merged.held, 2048);
        assert_eq!(merged.shared, 512);
    }

    #[test]
    fn gpu_cost_needs_two_samples() {
        let a = Gpu::default();
        assert!(gpu_cost(&a, &a, 1.0).is_none());
        let mut b = Gpu::default();
        b.clients.insert(1, GpuClient::default());
        // client missing from the earlier sample: no delta, no estimate
        assert!(gpu_cost(&a, &b, 1.0).is_none());
    }

    #[test]
    fn gpu_cost_sums_each_engine_not_just_the_busiest() {
        let mut a = Gpu::default();
        let mut b = Gpu::default();
        a.clients.insert(
            7,
            GpuClient {
                cycles: BTreeMap::from([("rcs".into(), 100), ("bcs".into(), 50)]),
                total_cycles: BTreeMap::from([("rcs".into(), 1_000), ("bcs".into(), 500)]),
                ..Default::default()
            },
        );
        b.clients.insert(
            7,
            GpuClient {
                cycles: BTreeMap::from([("rcs".into(), 200), ("bcs".into(), 100)]),
                total_cycles: BTreeMap::from([("rcs".into(), 2_000), ("bcs".into(), 1_000)]),
                ..Default::default()
            },
        );
        // render: 100/1000 * 2 s = 0.2 s; copy: 50/500 * 2 s = 0.2 s
        let c = gpu_cost(&a, &b, 2.0).unwrap();
        assert!((c.busy_s - 0.4).abs() < 1e-9, "{:?}", c);
    }

    #[test]
    fn gpu_cost_uses_absolute_engine_nanoseconds_when_available() {
        let mut a = Gpu::default();
        let mut b = Gpu::default();
        a.clients.insert(
            3,
            GpuClient {
                engine_ns: BTreeMap::from([("gfx".into(), 1_000_000_000)]),
                ..Default::default()
            },
        );
        b.clients.insert(
            3,
            GpuClient {
                engine_ns: BTreeMap::from([("gfx".into(), 1_500_000_000)]),
                ..Default::default()
            },
        );
        let c = gpu_cost(&a, &b, 1.0).unwrap();
        assert!((c.busy_s - 0.5).abs() < 1e-9);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_wakeups_include_non_leader_threads() {
        let dir = std::env::temp_dir().join(format!(
            "wcb-wakeups-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("100")).unwrap();
        fs::create_dir_all(dir.join("101")).unwrap();
        fs::write(
            dir.join("100/status"),
            "voluntary_ctxt_switches:\t4\nnonvoluntary_ctxt_switches:\t2\n",
        )
        .unwrap();
        fs::write(
            dir.join("101/status"),
            "voluntary_ctxt_switches:\t10\nnonvoluntary_ctxt_switches:\t5\n",
        )
        .unwrap();
        assert_eq!(
            wakeups_in_task_dir(&dir),
            21,
            "the leader (6) and a worker (15) must both count"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn status_parser_reads_both_switch_counters() {
        let s = "\
voluntary_ctxt_switches:\t4
nonvoluntary_ctxt_switches:\t2
Threads:\t3
";
        let st = parse_status(s);
        assert_eq!(st.wakeups, 6);
        assert_eq!(st.threads, 3);
    }

    #[test]
    fn desktop_is_derived_from_the_compositor_process() {
        assert_eq!(desktop_of("gnome-shell"), Some("GNOME"));
        assert_eq!(desktop_of("kwin_wayland"), Some("KDE Plasma"));
        assert_eq!(desktop_of("labwc"), Some("labwc"));
        assert_eq!(desktop_of("Alacritty"), None);
    }

    #[test]
    fn compositor_implementation_is_not_the_process_name() {
        assert_eq!(compositor_impl("gnome-shell"), "Mutter");
        assert_eq!(compositor_impl("kwin_wayland"), "KWin");
        assert_eq!(compositor_impl("sway"), "sway");
        assert_eq!(compositor_impl("cosmic-comp"), "cosmic-comp");
    }

    #[test]
    fn version_is_pulled_out_of_a_version_line() {
        assert_eq!(version_token("GNOME Shell 51.1").as_deref(), Some("51.1"));
        assert_eq!(version_token("sway version 1.11").as_deref(), Some("1.11"));
        assert_eq!(
            version_token("kwin 6.4.5 (compiled from ...)").as_deref(),
            Some("6.4.5")
        );
        assert_eq!(
            version_token("Hyprland, built from branch main at commit 1a2b3c (version: v0.51.0)")
                .as_deref(),
            Some("0.51.0")
        );
        // a build number or a word with a dot in it is not a release
        assert_eq!(version_token("niri built 1234"), None);
        assert_eq!(version_token("built from branch main"), None);
    }

    #[test]
    fn environment_names_a_desktop_only_when_it_agrees() {
        assert!(env_names("ubuntu:GNOME", "GNOME"));
        assert!(env_names("labwc:wlroots", "labwc"));
        assert!(env_names("KDE", "KDE Plasma"));
        assert!(!env_names("cosmic-comp-traffic:COSMIC", "GNOME"));
        assert!(!env_names("", "GNOME"));
    }

    #[test]
    fn a_stale_environment_is_flagged_and_not_adopted() {
        // GNOME Shell started from the user manager inheriting COSMIC's env
        let stale = Desktop {
            name: "GNOME".into(),
            env: "cosmic-comp-traffic:COSMIC".into(),
            detected: Some("GNOME"),
        };
        assert!(stale.mismatch());
        let consistent = Desktop {
            name: "ubuntu:GNOME".into(),
            env: "ubuntu:GNOME".into(),
            detected: Some("GNOME"),
        };
        assert!(!consistent.mismatch());
        // an unknown process cannot contradict the environment
        let unknown = Desktop {
            name: "COSMIC".into(),
            env: "COSMIC".into(),
            detected: None,
        };
        assert!(!unknown.mismatch());
    }
}
