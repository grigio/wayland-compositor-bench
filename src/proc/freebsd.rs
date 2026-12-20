//! FreeBSD backend for the measurement layer.
//!
//! Everything here uses native FreeBSD interfaces: `sysctl` (`KERN_PROC_*`,
//! `hw.*`, `vm.*`), `libprocstat`/`kinfo_getvmmap`, `libkvm` for system swap,
//! and `net.local.pcblist` for the Wayland listening socket. No `/proc` or
//! `/sys` path is read on this platform.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::mem::{size_of, MaybeUninit};
use std::path::PathBuf;
use std::sync::OnceLock;

use super::{Compositor, Gpu, MemStat, ProcStatus, Task, KNOWN};

const KVME_TYPE_VNODE: c_int = 2;
const KVME_TYPE_SWAP: c_int = 3;
const KVME_FLAG_SYSVSHM: c_int = 0x80;
const KVME_FLAG_POSIXSHM: c_int = 0x100;
const SHM_FLAGS: c_int = KVME_FLAG_SYSVSHM | KVME_FLAG_POSIXSHM;
const PS_FST_TYPE_SOCKET: c_int = 3;

/// Host `struct sockstat` on FreeBSD 16: `so_addr` is the first field.
/// libc's binding includes an older leading field, so define the layout we
/// actually receive from `procstat_get_socket_info`.
#[repr(C)]
struct Sockstat {
    so_addr: u64,
    so_pcb: u64,
    unp_conn: u64,
    dom_family: c_int,
    proto: c_int,
    so_rcv_sb_state: c_int,
    so_snd_sb_state: c_int,
    sa_local: [u8; 128],
    sa_peer: [u8; 128],
    sock_type: c_int,
    dname: [u8; 32],
    sendq: c_int,
    recvq: c_int,
}

// FreeBSD 16 ABI checks: `procstat_get_socket_info` writes this layout into
// the buffer we pass, so a mismatch would corrupt the PCB lookup.
const _: () = {
    assert!(size_of::<Sockstat>() == 344);
    assert!(std::mem::offset_of!(Sockstat, so_pcb) == 8);
    assert!(std::mem::offset_of!(Sockstat, unp_conn) == 16);
    assert!(std::mem::offset_of!(Sockstat, sa_local) == 40);
    assert!(std::mem::offset_of!(Sockstat, sock_type) == 296);
};
const _: () = assert!(size_of::<libc::kinfo_proc>() == 1088);
const _: () = assert!(size_of::<libc::kinfo_vmentry>() == 1160);

fn pagesize() -> u64 {
    static PAGESIZE: OnceLock<u64> = OnceLock::new();
    *PAGESIZE.get_or_init(|| {
        let mut v: u64 = 4096;
        let mut len = size_of::<u64>();
        let name = CString::new("hw.pagesize").unwrap();
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                &mut v as *mut u64 as *mut c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r == 0 && len == 8 && v > 0 {
            v
        } else if r == 0 && len == 4 {
            // The value was written as a 32-bit integer.
            let mut v32: u32 = 0;
            let mut l32 = size_of::<u32>();
            let r = unsafe {
                libc::sysctlbyname(
                    name.as_ptr(),
                    &mut v32 as *mut u32 as *mut c_void,
                    &mut l32,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if r == 0 && v32 > 0 {
                v32 as u64
            } else {
                4096
            }
        } else {
            let p = unsafe { libc::getpagesize() };
            if p > 0 {
                p as u64
            } else {
                4096
            }
        }
    })
}

fn c_bytes_to_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn c_chars_to_string(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().map(|&c| c as u8).collect();
    c_bytes_to_string(&bytes)
}

unsafe fn c_ptr_to_string(p: *const c_char, max: usize) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut out = Vec::new();
    for i in 0..max {
        let c = *p.add(i) as u8;
        if c == 0 {
            break;
        }
        out.push(c);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sysctl_by_name_raw(name: &str) -> Option<Vec<u8>> {
    let cname = CString::new(name).ok()?;
    let mut len = 0usize;
    let r = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    if len == 0 {
        return Some(Vec::new());
    }
    // A sysctl can grow between the size query and the value read; leave slack
    // and retry once if the kernel reports ENOMEM.
    for _ in 0..4 {
        let cap = len + 256;
        let mut buf = vec![0u8; cap];
        let mut got = cap;
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr() as *mut c_void,
                &mut got,
                std::ptr::null_mut(),
                0,
            )
        };
        if r == 0 {
            buf.truncate(got);
            return Some(buf);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOMEM) {
            return None;
        }
        len = got.max(cap);
    }
    None
}

fn sysctl_by_name(mib: &str) -> Option<Vec<u8>> {
    sysctl_by_name_raw(mib)
}

pub fn sysctl_string(name: &str) -> Option<String> {
    let b = sysctl_by_name(name)?;
    Some(c_bytes_to_string(&b).trim().to_string())
}

fn parse_numeric(bytes: &[u8]) -> Option<i64> {
    match bytes.len() {
        1 => Some(bytes[0] as i64),
        2 => Some(i16::from_ne_bytes([bytes[0], bytes[1]]) as i64),
        4 => Some(i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64),
        8 => Some(i64::from_ne_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        _ => None,
    }
}

fn parse_numeric_u64(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        1 => Some(bytes[0] as u64),
        2 => Some(u16::from_ne_bytes([bytes[0], bytes[1]]) as u64),
        4 => Some(u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64),
        8 => Some(u64::from_ne_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        _ => None,
    }
}

pub fn sysctl_u64(name: &str) -> Option<u64> {
    let b = sysctl_by_name(name)?;
    parse_numeric_u64(&b)
}

pub fn sysctl_i64(name: &str) -> Option<i64> {
    let b = sysctl_by_name(name)?;
    parse_numeric(&b)
}

fn sysctl_mib_raw(mib: &[c_int]) -> Option<Vec<u8>> {
    let mut len = 0usize;
    let r = unsafe {
        libc::sysctl(
            mib.as_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    if len == 0 {
        return Some(Vec::new());
    }
    // Process and socket lists can grow between the size query and the fetch.
    // On ENOMEM the kernel need not report the new length, so grow generously
    // and retry instead of assuming a few hundred bytes of slack is enough.
    let mut cap = len.saturating_add(4096);
    for _ in 0..8 {
        let mut buf = vec![0u8; cap];
        let mut got = cap;
        let r = unsafe {
            libc::sysctl(
                mib.as_ptr(),
                mib.len() as u32,
                buf.as_mut_ptr() as *mut c_void,
                &mut got,
                std::ptr::null_mut(),
                0,
            )
        };
        if r == 0 {
            buf.truncate(got);
            return Some(buf);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOMEM) {
            return None;
        }
        cap = cap.saturating_mul(2).max(got.saturating_add(4096));
    }
    None
}

/// Read one `struct kinfo_proc` array from a `KERN_PROC_*` sysctl.
fn kinfo_from_mib(mib: &[c_int]) -> Vec<libc::kinfo_proc> {
    let step = size_of::<libc::kinfo_proc>();
    let Some(bytes) = sysctl_mib_raw(mib) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(bytes.len() / step);
    let mut off = 0usize;
    while off + step <= bytes.len() {
        // Copy into an aligned buffer: `bytes` is a byte vector, and reading
        // `kinfo_proc` fields through an unaligned pointer would be UB.
        let mut kp = MaybeUninit::<libc::kinfo_proc>::zeroed();
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr().add(off),
                kp.as_mut_ptr() as *mut u8,
                step,
            );
        }
        out.push(unsafe { kp.assume_init() });
        // KERN_PROC output is a packed array of fixed-size records on this
        // ABI; `ki_structsize` matches sizeof(kinfo_proc).
        off += step;
    }
    out
}

fn session_sid() -> i32 {
    let sid = unsafe { libc::getsid(0) };
    if sid >= 0 {
        sid
    } else {
        unsafe { libc::getpid() }
    }
}

fn session_kinfo(include_threads: bool) -> Vec<libc::kinfo_proc> {
    let what = libc::KERN_PROC_SESSION
        | if include_threads {
            libc::KERN_PROC_INC_THREAD
        } else {
            0
        };
    kinfo_from_mib(&[libc::CTL_KERN, libc::KERN_PROC, what, session_sid()])
}

fn proc_by_pid(pid: u32) -> Option<libc::kinfo_proc> {
    let mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid as c_int,
    ];
    let mut kp = MaybeUninit::<libc::kinfo_proc>::zeroed();
    let mut len = size_of::<libc::kinfo_proc>();
    let r = unsafe {
        libc::sysctl(
            mib.as_ptr(),
            mib.len() as u32,
            kp.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || len < size_of::<libc::kinfo_proc>() {
        return None;
    }
    Some(unsafe { kp.assume_init() })
}

// ---------------------------------------------------------------- cgroup ---

/// FreeBSD has no cgroup v2 session files. The session is identified by the
/// login session ID (`ki_sid == getsid(0)`), which is exact for this user's
/// session rather than an approximation like a user slice.
pub fn cgroup_exact() -> bool {
    true
}

pub fn cgroup_label() -> &'static str {
    "FreeBSD login session (sid)"
}

pub fn cgroup_kind() -> &'static str {
    "bsd-session"
}

pub fn cgroup_paths() -> String {
    format!("FreeBSD session {}", session_sid())
}

fn rusage_usec(r: &libc::rusage) -> u64 {
    let ut = r.ru_utime.tv_sec.max(0) as u64 * 1_000_000 + r.ru_utime.tv_usec.max(0) as u64;
    let st = r.ru_stime.tv_sec.max(0) as u64 * 1_000_000 + r.ru_stime.tv_usec.max(0) as u64;
    ut + st
}

/// One `KERN_PROC_SESSION` pass without `KERN_PROC_INC_THREAD` (one aggregate
/// entry per process), yielding `(pid, resident pages)` deduplicated by PID
/// and sorted by PID. Both the PID list and the RSS sum come from this so the
/// two cannot disagree about which processes were seen.
fn session_rss_by_pid() -> Vec<(u32, u64)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for kp in session_kinfo(false) {
        let pid = kp.ki_pid as u32;
        if pid == 0 || !seen.insert(pid) {
            continue;
        }
        let pages = kp.ki_rssize.max(0) as u64;
        out.push((pid, pages));
    }
    out.sort_unstable_by_key(|(pid, _)| *pid);
    out
}

/// Every process in this login session, deduplicated by PID.
pub fn session_pids() -> Vec<u32> {
    session_rss_by_pid()
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

/// Session CPU time summed over every process's aggregate `ki_rusage`.
///
/// `KERN_PROC_SESSION` without `KERN_PROC_INC_THREAD` returns one entry per
/// process whose rusage includes threads that exited during the window;
/// iterating live threads alone loses their accumulated time at exit.
pub fn session_cpu_usec() -> u64 {
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for kp in session_kinfo(false) {
        let pid = kp.ki_pid as u32;
        if pid == 0 || !seen.insert(pid) {
            continue;
        }
        total = total.saturating_add(rusage_usec(&kp.ki_rusage));
    }
    total
}

fn session_rss_pages() -> u64 {
    session_rss_by_pid()
        .into_iter()
        .map(|(_, pages)| pages)
        .sum()
}

/// Scale the vmmap resident-page classification to an authoritative total in
/// MiB. Only the proportions come from vmmap; the total is the session's
/// `ki_rssize` sum. `kernel` is not available on FreeBSD and stays 0.
fn scaled_mem_stat_mib(
    anon_pages: u64,
    file_pages: u64,
    shmem_pages: u64,
    total_mib: f64,
) -> MemStat {
    let classified = anon_pages
        .saturating_add(file_pages)
        .saturating_add(shmem_pages);
    if classified == 0 || !total_mib.is_finite() || total_mib <= 0.0 {
        return MemStat::default();
    }
    let scale = total_mib / classified as f64;
    let mib = |pages: u64| pages as f64 * scale;
    MemStat {
        anon: mib(anon_pages),
        file: mib(file_pages),
        shmem: mib(shmem_pages),
        kernel: 0.0,
    }
}

fn session_vmmap_pages(procs: &[(u32, u64)]) -> (u64, u64, u64) {
    let mut anon = 0u64;
    let mut file = 0u64;
    let mut shmem = 0u64;
    for (pid, _) in procs {
        let Some(entries) = vmmap(*pid) else {
            continue;
        };
        for e in entries {
            let res = e.kve_resident;
            if res <= 0 {
                continue;
            }
            let flags = e.kve_flags;
            let t = e.kve_type;
            let r = res as u64;
            if flags & SHM_FLAGS != 0 {
                shmem += r;
            } else if t == KVME_TYPE_VNODE {
                file += r;
            } else if t == kvme_type_none() || t == libc::KVME_TYPE_DEFAULT || t == KVME_TYPE_SWAP {
                anon += r;
            }
        }
    }
    (anon, file, shmem)
}

/// Approximate breakdown of the login session's RSS by vmmap mapping type,
/// scaled to a total already measured by the snapshot.
///
/// FreeBSD has no cgroup `memory.stat`: the authoritative session memory is
/// the sum of `ki_rssize` over `KERN_PROC_SESSION`. vmmap's `kve_resident`
/// counts resident pages found in each mapping's backing objects (including
/// page-cache pages this process has not faulted in), so the resident
/// anon/file/shmem pages are used only as proportions and scaled to the
/// authoritative RSS. This keeps the shares summing to the snapshot's
/// `total_mib` even when session RSS moves between the cheap sample and the
/// vmmap walk. `kernel` is not measured and is reported as null.
pub fn session_mem_stat_for_total(total_mib: f64) -> MemStat {
    let procs = session_rss_by_pid();
    let (anon, file, shmem) = session_vmmap_pages(&procs);
    scaled_mem_stat_mib(anon, file, shmem, total_mib)
}

fn kvme_type_none() -> c_int {
    0
}

/// Session resident set, deduplicated per process. This is the FreeBSD stand-in
/// for `memory.current`; it deliberately excludes page cache that is not mapped
/// by a session process.
pub fn session_memory_current_mib() -> f64 {
    session_rss_pages() as f64 * pagesize() as f64 / 1_048_576.0
}

/// System-wide used swap, in MiB. FreeBSD has no per-session swap accounting,
/// so this is the swap device total from `libkvm` (or `swapinfo -k`).
pub fn session_swap_current_mib() -> f64 {
    if let Some(pages) = swap_used_pages_kvm() {
        return pages as f64 * pagesize() as f64 / 1_048_576.0;
    }
    swap_used_pages_cli()
        .map(|pages| pages as f64 * pagesize() as f64 / 1_048_576.0)
        .unwrap_or(0.0)
}

fn swap_used_pages_kvm() -> Option<u64> {
    let mut errbuf = [0 as c_char; 256];
    let kd = unsafe {
        libc::kvm_openfiles(
            std::ptr::null(),
            c"/dev/null".as_ptr(),
            std::ptr::null(),
            libc::O_RDONLY,
            errbuf.as_mut_ptr(),
        )
    };
    if kd.is_null() {
        return None;
    }
    const MAX: usize = 16;
    let mut swaps = [unsafe { std::mem::zeroed::<libc::kvm_swap>() }; MAX];
    let n = unsafe { libc::kvm_getswapinfo(kd, swaps.as_mut_ptr(), MAX as c_int, 0) };
    unsafe { libc::kvm_close(kd) };
    // `kvm_getswapinfo` returns the index of the cumulative-total slot; the
    // entries before it are per-device, and reading `swaps[n]` covers systems
    // with more devices than the array holds.
    let ti = usize::try_from(n).ok()?;
    if ti >= MAX {
        return None;
    }
    Some(swaps[ti].ksw_used as u64)
}

/// Sum the `Used` column of `swapinfo -k`, using its header when present and
/// ignoring a `Total` summary row so multiple swap devices are not double
/// counted. Returns `None` when no numeric row was found.
fn parse_swapinfo_kib(text: &str) -> Option<u64> {
    let mut used_col: Option<usize> = None;
    let mut total = 0u64;
    let mut rows = 0usize;
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.is_empty() {
            continue;
        }
        if f[0].eq_ignore_ascii_case("Device") {
            used_col = f.iter().position(|c| c.eq_ignore_ascii_case("Used"));
            continue;
        }
        if f[0].eq_ignore_ascii_case("Total") {
            continue;
        }
        let idx = used_col.unwrap_or(2);
        let Some(v) = f.get(idx).and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        total = total.saturating_add(v);
        rows += 1;
    }
    (rows > 0).then_some(total)
}

fn swap_used_pages_cli() -> Option<u64> {
    let out = std::process::Command::new("swapinfo")
        .args(["-k"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let kib = parse_swapinfo_kib(&text)?;
    Some(kib.saturating_mul(1024) / pagesize())
}

/// No kernel high-water mark exists for a FreeBSD login session; peaks are
/// sampled by the benchmark itself (see `memory_peak_available`).
pub fn session_memory_peak_mib() -> f64 {
    0.0
}

/// Cheap sample for the 25 ms peak poller: no vmmap walk, just the session's
/// resident pages from one `KERN_PROC_SESSION` sysctl.
pub fn session_working_set_bytes() -> u64 {
    session_rss_pages() * pagesize()
}

// ------------------------------------------------------------------ proc ---

pub fn comm(pid: u32) -> Option<String> {
    let kp = proc_by_pid(pid)?;
    let s = c_chars_to_string(&kp.ki_comm);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn cmdline(pid: u32) -> String {
    let mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_ARGS,
        pid as c_int,
    ];
    let Some(raw) = sysctl_mib_raw(&mib) else {
        return String::new();
    };
    raw.split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part))
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

pub fn tasks(pid: u32) -> Vec<Task> {
    let mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID | libc::KERN_PROC_INC_THREAD,
        pid as c_int,
    ];
    let mut out = Vec::new();
    for kp in kinfo_from_mib(&mib) {
        if kp.ki_pid != pid as c_int {
            continue;
        }
        let tid = kp.ki_tid as u32;
        let td = c_chars_to_string(&kp.ki_tdname);
        let comm = if td.is_empty() {
            c_chars_to_string(&kp.ki_comm)
        } else {
            td
        };
        let ns = rusage_usec(&kp.ki_rusage).saturating_mul(1000);
        out.push(Task { tid, comm, ns });
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.ns));
    out
}

fn vmmap_path(e: &libc::kinfo_vmentry) -> String {
    unsafe { c_ptr_to_string(e.kve_path.as_ptr() as *const c_char, 1024) }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ObjKey {
    Vnode(u64, u64),
    SysvShm(u64, u32),
    PosixShm(String),
    Anon(u64),
    Map(u64, u64),
}

#[derive(Clone, Debug)]
struct PssMapping {
    key: ObjKey,
    resident: i64,
    ref_count: i32,
    scalable: bool,
}

#[derive(Default)]
struct PssGroup {
    resident: i64,
    entries: u64,
    max_ref: i32,
    scalable: bool,
}

fn pss_mapping(e: &libc::kinfo_vmentry) -> PssMapping {
    let t = e.kve_type;
    let flags = e.kve_flags;
    let vnode = t == KVME_TYPE_VNODE;
    let anon = t == kvme_type_none() || t == libc::KVME_TYPE_DEFAULT || t == KVME_TYPE_SWAP;
    // `kinfo_vmentry` stores the vnode fsid and the anonymous-object handle in
    // the same union; libc's binding names that slot `kve_vn_fsid`. Only read
    // it as an object handle for anonymous mappings.
    let anon_obj = e.kve_vn_fsid;
    let (key, scalable) = if flags & KVME_FLAG_SYSVSHM != 0 {
        if e.kve_vn_fileid != 0 || e.kve_vn_fsid_freebsd11 != 0 {
            // SysV shm writes the key to fileid and the generation sequence to
            // the old 32-bit fsid field; there is no vnode path.
            (
                ObjKey::SysvShm(e.kve_vn_fileid, e.kve_vn_fsid_freebsd11),
                true,
            )
        } else {
            (ObjKey::Map(e.kve_start, e.kve_end), false)
        }
    } else if flags & KVME_FLAG_POSIXSHM != 0 {
        let path = vmmap_path(e);
        if !path.is_empty() && path != "anon" {
            (ObjKey::PosixShm(path), true)
        } else {
            (ObjKey::Map(e.kve_start, e.kve_end), false)
        }
    } else if vnode {
        let (fsid, fileid) = (e.kve_vn_fsid, e.kve_vn_fileid);
        if fsid != 0 || fileid != 0 {
            (ObjKey::Vnode(fsid, fileid), true)
        } else {
            (ObjKey::Map(e.kve_start, e.kve_end), false)
        }
    } else if anon && anon_obj != 0 {
        (ObjKey::Anon(anon_obj), true)
    } else {
        (ObjKey::Map(e.kve_start, e.kve_end), false)
    };
    PssMapping {
        key,
        resident: e.kve_resident.max(0) as i64,
        ref_count: e.kve_ref_count.max(0),
        scalable,
    }
}

/// Proportional resident pages from grouped mappings.
///
/// FreeBSD's `kinfo_vmentry` has no per-page mapcount. `kve_resident` counts
/// resident pages in the mapping's backing objects, which can exceed the
/// process's RSS (shared file pages mapped in several segments or already in
/// page cache), while `kve_ref_count` is the VM object's active reference
/// count, not the number of sharing processes: it includes shadow objects and
/// transient references. Estimate sharers as
/// `ceil(max_ref_count / entries_for_object_in_process)`, which normalises the
/// raw reference count by the mappings this process contributes. Because
/// extra references inflate the estimate, shared file/shm pages are
/// under-counted rather than over-counted; unidentifiable mappings (no object
/// handle or path) are counted in full. The caller scales the result to the
/// process's authoritative `ki_rssize` via [`scale_pss_pages`].
fn pss_pages(mappings: &[PssMapping]) -> f64 {
    let mut groups: BTreeMap<ObjKey, PssGroup> = BTreeMap::new();
    for m in mappings {
        let g = groups.entry(m.key.clone()).or_default();
        // Count every mapping entry, even one with no resident pages yet: the
        // object's references include all of this process's ranges.
        g.entries += 1;
        if m.resident > 0 {
            g.resident += m.resident;
        }
        g.max_ref = g.max_ref.max(m.ref_count);
        g.scalable |= m.scalable;
    }
    let mut pages = 0.0f64;
    for g in groups.values() {
        if g.resident <= 0 {
            continue;
        }
        if g.scalable {
            let entries = g.entries.max(1) as f64;
            let sharers = (g.max_ref as f64 / entries).ceil().max(1.0);
            pages += g.resident as f64 / sharers;
        } else {
            pages += g.resident as f64;
        }
    }
    pages
}

/// Scale a mapping-based PSS estimate to the process RSS.
///
/// `kve_resident` totals backing-object residency, which can be larger or
/// (because of kernel stacks) smaller than `ki_rssize`. Scaling preserves the
/// sharing proportions while keeping PSS bounded by the authoritative RSS.
fn scale_pss_pages(pss_pages: f64, mapped_pages: i64, rss_pages: u64) -> f64 {
    if pss_pages <= 0.0 || mapped_pages <= 0 || rss_pages == 0 {
        return 0.0;
    }
    pss_pages * rss_pages as f64 / mapped_pages as f64
}

/// Approximate proportional set size of one process, in KiB.
///
/// See [`pss_pages`] for the sharing model: on FreeBSD this is an approximation
/// from `kinfo_getvmmap`, not the exact per-page mapcount Linux provides via
/// `smaps_rollup`.
pub fn pss_kb(pid: u32) -> u64 {
    let Some(entries) = vmmap(pid) else {
        return 0;
    };
    let mappings: Vec<PssMapping> = entries.iter().map(pss_mapping).collect();
    let mapped_pages: i64 = mappings.iter().map(|m| m.resident).sum();
    let pss = scale_pss_pages(
        pss_pages(&mappings),
        mapped_pages,
        proc_by_pid(pid)
            .map(|kp| kp.ki_rssize.max(0) as u64)
            .unwrap_or(0),
    );
    let bytes = pss * pagesize() as f64;
    (bytes / 1024.0).round().max(0.0) as u64
}

fn vmmap(pid: u32) -> Option<Vec<libc::kinfo_vmentry>> {
    let mut cnt: c_int = 0;
    let ptr = unsafe { libc::kinfo_getvmmap(pid as libc::pid_t, &mut cnt) };
    if ptr.is_null() {
        return None;
    }
    let n = if cnt > 0 { cnt as usize } else { 0 };
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let e = unsafe { std::ptr::read_unaligned(ptr.add(i)) };
        out.push(e);
    }
    unsafe { libc::free(ptr as *mut c_void) };
    Some(out)
}

/// Mapped path strings for one process: `kinfo_getvmmap` is native FreeBSD
/// and replaces Linux `/proc/<pid>/maps` for Mesa detection.
pub fn mapped_paths(pid: u32) -> Option<Vec<String>> {
    let entries = vmmap(pid)?;
    let mut out = Vec::new();
    for e in entries {
        let path = vmmap_path(&e);
        if !path.is_empty() {
            out.push(path);
        }
    }
    Some(out)
}

/// `/dev/dri/*` device paths held open by a process, via `procstat_getfiles`.
/// Used to rank the compositor's GPU card ahead of idle GPUs.
pub fn open_dri_paths(pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    let ps = unsafe { libc::procstat_open_sysctl() };
    if ps.is_null() {
        return out;
    }
    unsafe {
        let mut count: u32 = 0;
        let kp = libc::procstat_getprocs(ps, libc::KERN_PROC_PID, pid as c_int, &mut count);
        if !kp.is_null() && count > 0 {
            let fl = libc::procstat_getfiles(ps, kp, 0);
            if !fl.is_null() {
                let mut f = (*fl).stqh_first;
                while !f.is_null() {
                    if !(*f).fs_path.is_null() {
                        let path = CStr::from_ptr((*f).fs_path).to_string_lossy();
                        if path.starts_with("/dev/dri/") {
                            out.push(path.into_owned());
                        }
                    }
                    f = (*f).next.stqe_next;
                }
                libc::procstat_freefiles(ps, fl);
            }
        }
        if !kp.is_null() {
            libc::procstat_freeprocs(ps, kp);
        }
        libc::procstat_close(ps);
    }
    out
}

/// Resident memory of every process, grouped by `ki_comm`, largest first, MiB.
pub fn ram_by_name() -> Vec<(String, f64)> {
    let all = kinfo_from_mib(&[libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PROC]);
    let page_mib = pagesize() as f64 / 1_048_576.0;
    let mut by_name: HashMap<String, f64> = HashMap::new();
    let mut seen = HashSet::new();
    for kp in all {
        let pid = kp.ki_pid as u32;
        if pid == 0 || !seen.insert(pid) {
            continue;
        }
        if kp.ki_rssize <= 0 {
            continue;
        }
        let name = {
            let s = c_chars_to_string(&kp.ki_comm);
            if s.is_empty() {
                format!("pid {pid}")
            } else {
                s
            }
        };
        *by_name.entry(name).or_insert(0.0) += kp.ki_rssize as f64 * page_mib;
    }
    let mut out: Vec<(String, f64)> = by_name.into_iter().collect();
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out
}

/// PSS of a process and its descendants, in KiB.
pub fn pss_tree(pid: u32) -> (u64, Vec<u32>) {
    let all = kinfo_from_mib(&[libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PROC]);
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut seen_pids = HashSet::new();
    for kp in all {
        let p = kp.ki_pid as u32;
        if p == 0 || !seen_pids.insert(p) {
            continue;
        }
        let ppid = kp.ki_ppid as u32;
        children.entry(ppid).or_default().push(p);
    }
    let mut total = 0u64;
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

pub fn status(pid: u32) -> ProcStatus {
    let Some(kp) = proc_by_pid(pid) else {
        return ProcStatus::default();
    };
    let r = &kp.ki_rusage;
    ProcStatus {
        wakeups: r.ru_nvcsw.max(0) as u64 + r.ru_nivcsw.max(0) as u64,
        threads: kp.ki_numthreads.max(0) as u32,
    }
}

pub fn process_wakeups(pid: u32) -> u64 {
    status(pid).wakeups
}

/// Process CPU time in nanoseconds from the aggregate `ki_rusage`, including
/// threads that have already exited.
pub fn cpu_time_ns(pid: u32) -> Option<u64> {
    let kp = proc_by_pid(pid)?;
    Some(rusage_usec(&kp.ki_rusage).saturating_mul(1000))
}

pub fn cpu_procs() -> Vec<(u32, String, u64)> {
    let mut out = Vec::new();
    for pid in session_pids() {
        let Some(ns) = cpu_time_ns(pid) else {
            continue;
        };
        let name = comm(pid).unwrap_or_else(|| format!("pid {pid}"));
        out.push((pid, name, ns));
    }
    out
}

// ------------------------------------------------------------------- gpu ---

/// DRM fdinfo client counters do not exist on FreeBSD; GPU time and GPU memory
/// are unavailable rather than zero.
pub fn gpu(_pid: u32) -> Gpu {
    Gpu::default()
}

// ----------------------------------------------------------- compositor ----

fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    let b = buf.get(off..off + 8)?;
    Some(u64::from_ne_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn sockaddr_un_path(buf: &[u8]) -> Option<String> {
    // sockaddr_un: sun_len(1), sun_family(1), sun_path(104), padded to 106.
    // FreeBSD fills sun_len with the used length; the bytes after it in the
    // fixed-size sa_local buffer are leftover memory, not a NUL-terminated
    // path, so honour sun_len when it is present and sane.
    if buf.len() < 4 {
        return None;
    }
    let path_bytes = &buf[2..buf.len().min(106)];
    let sun_len = buf[0] as usize;
    let used = if sun_len > 2 && sun_len <= 2 + path_bytes.len() {
        &path_bytes[..sun_len - 2]
    } else {
        path_bytes
    };
    let end = used.iter().position(|&b| b == 0).unwrap_or(used.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&used[..end]).into_owned())
}

/// Resolve the `WAYLAND_DISPLAY` listening PCB from `net.local.stream.pcblist`.
/// Returns the unp PCB address shared by the PCB entry and its sockets.
fn wayland_listening_pcb(buf: &[u8], want: &str) -> Option<u64> {
    // `xig_len` (32 on current FreeBSD) is the offset of the first xunpcb; the
    // rest of xinpgen is header/padding. Records are length-prefixed by xu_len.
    let first = read_u64_le(buf, 0)? as usize;
    if first < 8 || first >= buf.len() {
        return None;
    }
    let mut off = first;
    let end = buf.len();
    while off + 8 <= end {
        let len = read_u64_le(buf, off)? as usize;
        if len == 0 {
            break;
        }
        if len < 8 || off.checked_add(len)? > end {
            break;
        }
        let rec = &buf[off..off + len];
        // xunpcb:
        //   0  xu_len
        //   8  xu_unpp
        //   24 unp_conn
        //   152 xu_addr (sockaddr_un union, 256 bytes)
        //   664 xu_socket; so_pcb at +16 => 680
        if rec.len() >= 688 {
            let unpp = read_u64_le(rec, 8)?;
            let conn = read_u64_le(rec, 24)?;
            let so_pcb = read_u64_le(rec, 680)?;
            if conn == 0 && so_pcb == unpp {
                if let Some(path) = sockaddr_un_path(&rec[152..408]) {
                    if path == want {
                        return Some(unpp);
                    }
                }
            }
        }
        off += len;
    }
    None
}

fn wayland_socket_path() -> Option<PathBuf> {
    let name = std::env::var("WAYLAND_DISPLAY").ok()?;
    if name.is_empty() {
        return None;
    }
    let path = if name.starts_with('/') {
        PathBuf::from(&name)
    } else {
        let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
        PathBuf::from(dir).join(&name)
    };
    Some(path)
}

fn process_holds_pcb(ps: *mut libc::procstat, kp: *mut libc::kinfo_proc, pcb: u64) -> bool {
    if kp.is_null() {
        return false;
    }
    let fl = unsafe { libc::procstat_getfiles(ps, kp, 0) };
    if fl.is_null() {
        return false;
    }
    let mut held = false;
    unsafe {
        let mut f = (*fl).stqh_first;
        while !f.is_null() {
            if (*f).fs_type == PS_FST_TYPE_SOCKET {
                let mut ss = MaybeUninit::<Sockstat>::zeroed();
                let mut errbuf = [0 as c_char; 128];
                let r = libc::procstat_get_socket_info(
                    ps,
                    f,
                    ss.as_mut_ptr() as *mut libc::sockstat,
                    errbuf.as_mut_ptr(),
                );
                if r == 0 {
                    let ss = ss.assume_init();
                    if ss.so_pcb == pcb {
                        held = true;
                        break;
                    }
                }
            }
            f = (*f).next.stqe_next;
        }
        libc::procstat_freefiles(ps, fl);
    }
    held
}

fn find_pcb_holder(pids: &[u32], pcb: u64) -> Option<Compositor> {
    let ps = unsafe { libc::procstat_open_sysctl() };
    if ps.is_null() {
        return None;
    }
    let mut candidates: Vec<Compositor> = Vec::new();
    unsafe {
        for &pid in pids {
            let mut count: u32 = 0;
            let kp = libc::procstat_getprocs(
                ps,
                libc::KERN_PROC_PID,
                pid as c_int,
                &mut count as *mut u32,
            );
            if kp.is_null() || count == 0 {
                if !kp.is_null() {
                    libc::procstat_freeprocs(ps, kp);
                }
                continue;
            }
            if process_holds_pcb(ps, kp, pcb) {
                let name = comm(pid).unwrap_or_else(|| format!("pid {pid}"));
                candidates.push(Compositor {
                    pid,
                    name,
                    source: "socket",
                });
            }
            libc::procstat_freeprocs(ps, kp);
        }
    }
    unsafe { libc::procstat_close(ps) };
    candidates.sort_by_key(|c| (!KNOWN.contains(&c.name.as_str()), c.pid));
    candidates.into_iter().next()
}

pub(crate) fn socket_compositor() -> Option<Compositor> {
    let path = wayland_socket_path()?;
    let want = path.to_string_lossy().into_owned();
    let raw = sysctl_by_name("net.local.stream.pcblist")?;
    let mut pcb = wayland_listening_pcb(&raw, &want);
    if pcb.is_none() {
        // The kernel records the canonical path when a bind went through a
        // symlinked runtime directory.
        if let Ok(canon) = std::fs::canonicalize(&path) {
            pcb = wayland_listening_pcb(&raw, &canon.to_string_lossy());
        }
    }
    let pcb = pcb?;
    // The compositor is normally in this login session; fall back to scanning
    // every process for a socket shared with another session.
    if let Some(c) = find_pcb_holder(&session_pids(), pcb) {
        return Some(c);
    }
    let all = kinfo_from_mib(&[libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PROC]);
    let mut seen = HashSet::new();
    let pids: Vec<u32> = all
        .iter()
        .filter_map(|kp| {
            let p = kp.ki_pid as u32;
            (p > 0 && seen.insert(p)).then_some(p)
        })
        .collect();
    find_pcb_holder(&pids, pcb)
}

// ------------------------------------------------------------------ misc ---

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_pids_include_this_process() {
        let pids = session_pids();
        assert!(
            pids.contains(&std::process::id()),
            "own pid missing from FreeBSD session"
        );
    }

    #[test]
    fn session_cpu_is_nonzero_after_work() {
        let a = session_cpu_usec();
        let mut x = 0u64;
        for i in 0..100_000u64 {
            x = x.wrapping_add(i * i);
        }
        std::hint::black_box(x);
        let b = session_cpu_usec();
        assert!(b >= a, "{b} < {a}");
        assert!(b > 0);
    }

    #[test]
    fn tasks_carry_thread_time() {
        let t = tasks(std::process::id());
        assert!(!t.is_empty());
        assert!(t.windows(2).all(|w| w[0].ns >= w[1].ns));
        assert!(t.iter().map(|x| x.ns).sum::<u64>() > 0);
    }

    #[test]
    fn cpu_time_ns_aggregates_exited_threads() {
        let pid = std::process::id();
        let start = cpu_time_ns(pid).expect("own cpu time");
        let thr = std::thread::spawn(|| {
            let mut x = 0u64;
            for i in 0..2_000_000u64 {
                x = x.wrapping_add(i.wrapping_mul(i));
            }
            std::hint::black_box(x);
        });
        thr.join().unwrap();
        let live: u64 = tasks(pid).iter().map(|t| t.ns).sum();
        let kp = proc_by_pid(pid).expect("own kinfo_proc");
        let ns = cpu_time_ns(pid).expect("own cpu time");
        let kp_ns = rusage_usec(&kp.ki_rusage).saturating_mul(1000);
        assert!(ns >= kp_ns, "cpu_time_ns {ns} predates rusage {kp_ns}");
        assert!(ns > start, "exited thread time must show up");
        assert!(ns >= live, "aggregate {ns} < live threads {live}");
    }

    #[test]
    fn status_uses_aggregate_rusage_and_thread_count() {
        let pid = std::process::id();
        let wakeups = |kp: &libc::kinfo_proc| {
            let r = &kp.ki_rusage;
            r.ru_nvcsw.max(0) as u64 + r.ru_nivcsw.max(0) as u64
        };
        // Other tests run concurrently in this process, so the counters advance
        // between sysctls. Bracket each call with its own snapshots instead of
        // comparing two separate reads for equality.
        let before = proc_by_pid(pid).expect("own kinfo_proc");
        let st = status(pid);
        let after = proc_by_pid(pid).expect("own kinfo_proc");
        assert!(st.threads >= 1);
        assert!(
            st.wakeups >= wakeups(&before) && st.wakeups <= wakeups(&after),
            "wakeups {} outside {}..={}",
            st.wakeups,
            wakeups(&before),
            wakeups(&after)
        );
        let before = proc_by_pid(pid).expect("own kinfo_proc");
        let pw = process_wakeups(pid);
        let after = proc_by_pid(pid).expect("own kinfo_proc");
        assert!(
            pw >= wakeups(&before) && pw <= wakeups(&after),
            "process_wakeups {pw} outside {}..={}",
            wakeups(&before),
            wakeups(&after)
        );
    }

    #[test]
    fn kinfo_proc_and_comm_describe_this_process() {
        let kp = proc_by_pid(std::process::id()).expect("own kinfo_proc");
        assert!(kp.ki_ppid > 0);
        let c = comm(std::process::id()).expect("own comm");
        assert!(!c.is_empty());
    }

    #[test]
    fn vmmap_pss_is_positive_and_bounded() {
        let kb = pss_kb(std::process::id());
        assert!(kb > 0, "own PSS is zero");
        let kp = proc_by_pid(std::process::id()).expect("own kinfo_proc");
        let rss_kb = kp.ki_rssize.max(0) as u64 * pagesize() / 1024;
        assert!(kb <= rss_kb, "PSS {kb} KiB exceeds RSS {rss_kb} KiB");
        let rss = ram_by_name();
        assert!(rss.iter().any(|(_, m)| *m > 0.0));
    }

    #[test]
    fn pss_scaling_is_bounded_by_rss() {
        // Backing-object residency (150 pages) is scaled to 100 RSS pages.
        let pss = scale_pss_pages(75.0, 150, 100);
        assert!((pss - 50.0).abs() < 1e-9);
        assert_eq!(scale_pss_pages(75.0, 0, 100), 0.0);
        assert_eq!(scale_pss_pages(75.0, 150, 0), 0.0);
    }

    #[test]
    fn pss_tree_contains_this_process() {
        let (total, pids) = pss_tree(std::process::id());
        assert!(pids.contains(&std::process::id()));
        assert!(total > 0);
    }

    #[test]
    fn swap_usage_is_available() {
        // The probe machine has encrypted swap; if a system has none, zero is
        // correct, so only assert the call does not fail.
        let mib = session_memory_current_mib();
        assert!(mib > 0.0);
        let _ = session_swap_current_mib();
    }

    #[test]
    fn kvm_swap_total_slot_matches_swapinfo() {
        let Some(kvm) = swap_used_pages_kvm() else {
            return;
        };
        if kvm == 0 {
            return;
        }
        if let Some(cli) = swap_used_pages_cli() {
            assert!(
                kvm.abs_diff(cli) <= 16,
                "kvm {kvm} pages vs swapinfo {cli} pages"
            );
        }
    }

    #[test]
    fn swapinfo_parser_uses_the_used_column_and_ignores_totals() {
        let text = "Device 1K-blocks Used Avail Capacity\n\
                    /dev/da0p2 1000 250 750 25%\n\
                    /dev/da1p2 2000 300 1700 15%\n\
                    Total 3000 550 2450 20%\n";
        assert_eq!(parse_swapinfo_kib(text), Some(550));
        assert_eq!(parse_swapinfo_kib(""), None);
        assert_eq!(parse_swapinfo_kib("Device 1K-blocks  Used\n"), None);
    }

    #[test]
    fn vmmap_breakdown_is_scaled_to_authoritative_rss() {
        // vmmap resident totals can exceed or undercount ki_rssize; the
        // breakdown must keep its proportions and sum to the RSS total.
        let m = scaled_mem_stat_mib(600, 300, 100, 800.0);
        assert!((m.anon + m.file + m.shmem - 800.0).abs() < 1e-9);
        assert!((m.anon - 480.0).abs() < 1e-9);
        assert!((m.file - 240.0).abs() < 1e-9);
        assert!((m.shmem - 80.0).abs() < 1e-9);
        assert_eq!(m.kernel, 0.0);
        // Scaling to a snapshot's already measured total stays consistent.
        let m = scaled_mem_stat_mib(600, 300, 100, 123.5);
        assert!((m.anon + m.file + m.shmem - 123.5).abs() < 1e-9);
        assert!((m.anon / m.file - 2.0).abs() < 1e-9);
        // No readable mappings: do not invent a 100 % anonymous session.
        let empty = scaled_mem_stat_mib(0, 0, 0, 800.0);
        assert_eq!(empty.anon + empty.file + empty.shmem, 0.0);
        let empty = scaled_mem_stat_mib(0, 0, 0, 123.5);
        assert_eq!(empty.anon + empty.file + empty.shmem, 0.0);
    }

    fn mapping(key: ObjKey, resident: i64, ref_count: i32, scalable: bool) -> PssMapping {
        PssMapping {
            key,
            resident,
            ref_count,
            scalable,
        }
    }

    #[test]
    fn pss_normalizes_reference_counts_by_entries_in_this_process() {
        let maps = vec![
            // One file mapped in four segments by a single process: ref=4 and
            // entries=4 mean one sharer, so all 100 pages count.
            mapping(ObjKey::Vnode(1, 10), 25, 4, true),
            mapping(ObjKey::Vnode(1, 10), 25, 4, true),
            mapping(ObjKey::Vnode(1, 10), 25, 4, true),
            mapping(ObjKey::Vnode(1, 10), 25, 4, true),
            // Shared file with 12 object refs over 4 entries: 3 sharers.
            mapping(ObjKey::Vnode(1, 20), 50, 12, true),
            mapping(ObjKey::Vnode(1, 20), 50, 12, true),
            mapping(ObjKey::Vnode(1, 20), 0, 12, true),
            mapping(ObjKey::Vnode(1, 20), 0, 12, true),
            // Fork-shared anonymous object: ref=2 over one entry.
            mapping(ObjKey::Anon(7), 40, 2, true),
            // Private/anonymous fallback without object identity is not divided.
            mapping(ObjKey::Map(0x1000, 0x2000), 30, 2, false),
            // Two SysV shm entries with 6 refs: estimate 3 sharers.
            mapping(ObjKey::SysvShm(11, 1), 10, 6, true),
            mapping(ObjKey::SysvShm(11, 1), 10, 6, true),
            // POSIX shm is keyed by name: same name merges, different names not.
            mapping(ObjKey::PosixShm("/a".into()), 12, 4, true),
            mapping(ObjKey::PosixShm("/a".into()), 0, 4, true),
            mapping(ObjKey::PosixShm("/b".into()), 10, 2, true),
        ];
        let pages = pss_pages(&maps);
        let expected = 100.0 + 100.0 / 3.0 + 20.0 + 30.0 + 20.0 / 3.0 + 12.0 / 2.0 + 10.0 / 2.0;
        assert!(
            (pages - expected).abs() < 1e-9,
            "pages {pages} != expected {expected}"
        );
    }

    #[test]
    fn pss_zero_resident_entries_still_contribute_to_entry_count() {
        let maps = vec![
            mapping(ObjKey::Vnode(1, 30), 100, 4, true),
            mapping(ObjKey::Vnode(1, 30), 0, 4, true),
            mapping(ObjKey::Vnode(1, 30), 0, 4, true),
            mapping(ObjKey::Vnode(1, 30), 0, 4, true),
        ];
        assert!((pss_pages(&maps) - 100.0).abs() < 1e-9);
    }

    #[test]
    fn status_counts_wakeups_and_threads() {
        let st = status(std::process::id());
        assert!(st.threads >= 1);
        let _ = st.wakeups;
    }

    #[test]
    fn gpu_counters_are_unavailable_not_zero_clients() {
        assert!(!gpu(std::process::id()).available());
    }

    #[test]
    fn xunpcb_ignores_zero_and_short_records() {
        let buf = [0u8; 64];
        assert!(wayland_listening_pcb(&buf, "/nonexistent").is_none());
    }

    #[test]
    fn sockaddr_un_honours_sun_len_over_trailing_bytes() {
        let path = b"/var/run/xdg/g/wayland-1";
        let mut buf = vec![0u8; 106];
        buf[0] = (2 + path.len()) as u8;
        buf[1] = 1;
        buf[2..2 + path.len()].copy_from_slice(path);
        buf[2 + path.len()..2 + path.len() + 4].copy_from_slice(b"junk");
        assert_eq!(
            sockaddr_un_path(&buf).as_deref(),
            Some("/var/run/xdg/g/wayland-1")
        );
    }

    #[test]
    fn find_socket_holder_for_own_wayland_or_none() {
        // Only exercises the live path when the test runner is inside a
        // Wayland session; otherwise it must simply return None.
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var_os("XDG_RUNTIME_DIR").is_some()
        {
            let _ = socket_compositor();
        }
    }
}
