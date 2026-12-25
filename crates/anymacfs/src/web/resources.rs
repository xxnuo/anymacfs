use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::collections::{HashSet, VecDeque};
#[cfg(target_os = "linux")]
use std::fs;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::web::WebSessionSnapshot;

const MIN_SAMPLE_INTERVAL: Duration = Duration::from_millis(400);
const MAX_TREE_DEPTH: usize = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceUsageSnapshot {
    /// Whole-machine CPU percentage in tenths of a percent (`0..=1000` => `0.0%..=100.0%`).
    pub cpu_pct_x10: u16,
    /// Sum of PSS across tracked AnyMacFS and QEMU processes (falls back to VmRSS), in bytes.
    pub memory_rss_bytes: u64,
    /// Effective host/container memory limit (smaller positive value of MemTotal and cgroup v2 memory.max).
    pub memory_total_bytes: u64,
    /// Aggregated FUSE read throughput across mounted disks, in bytes per second.
    pub io_read_bytes_per_sec: u64,
    /// Aggregated FUSE write throughput across mounted disks, in bytes per second.
    pub io_write_bytes_per_sec: u64,
    /// Number of tracked processes included in this sample.
    pub process_count: u32,
    /// Whether any tracked `qemu*` child process is currently running.
    pub vm_running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcSample {
    pub pid: u32,
    pub total_ticks: u64,
    pub rss_bytes: u64,
    pub is_qemu: bool,
}

/// Parses Linux `/proc/<pid>/stat`, returning `(comm, utime + stime, rss_pages)`.
pub(crate) fn parse_proc_stat(content: &str) -> Option<(String, u64, u64)> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = content[open + 1..close].to_string();
    let rest = content.get(close + 1..)?.trim_start();
    let mut fields = rest.split_whitespace();
    // After `) `, index 0 is field 3 (`state`):
    // field 14 (`utime`) => idx 11, field 15 (`stime`) => idx 12, field 24 (`rss`) => idx 21.
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let rss_raw: i64 = fields.nth(8)?.parse().ok()?;
    let rss_pages = rss_raw.max(0) as u64;
    Some((comm, utime.saturating_add(stime), rss_pages))
}

pub(crate) fn is_tracked_child_comm(comm: &str, root_comm: &str) -> bool {
    let c = comm.trim();
    if c.is_empty() {
        return false;
    }
    let r = root_comm.trim();
    if !r.is_empty() && c == r {
        return true;
    }
    let lower = c.to_ascii_lowercase();
    lower.starts_with("anymacfs") || lower.starts_with("qemu") || lower.starts_with("fusermount")
}

/// Parses Linux `/proc/<pid>/smaps_rollup`, returning `Pss` in bytes.
pub(crate) fn parse_smaps_rollup_pss_bytes(content: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let rest = line.strip_prefix("Pss:")?;
        let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
        Some(kib.saturating_mul(1024))
    })
}

#[cfg(target_os = "linux")]
fn read_proc_pss_bytes(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    parse_smaps_rollup_pss_bytes(&text).filter(|&b| b > 0)
}

fn read_page_size() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if ps > 0 { ps as u64 } else { 4096 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        4096
    }
}

fn read_clk_tck() -> f64 {
    #[cfg(target_os = "linux")]
    {
        let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if tck > 0 { tck as f64 } else { 100.0 }
    }
    #[cfg(target_os = "windows")]
    {
        // GetProcessTimes returns 100-nanosecond intervals (10,000,000 ticks/sec).
        10_000_000.0
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        100.0
    }
}

fn read_num_cpus() -> f64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0)
}

#[cfg(target_os = "linux")]
fn read_total_memory_bytes() -> u64 {
    let meminfo_bytes = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let rest = line.strip_prefix("MemTotal:")?;
                let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
                Some(kib.saturating_mul(1024))
            })
        })
        .unwrap_or(0);

    let cgroup_bytes = fs::read_to_string("/sys/fs/cgroup/memory.max")
        .ok()
        .and_then(|text| {
            let trimmed = text.trim();
            if trimmed == "max" || trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<u64>().ok().filter(|&v| v > 0)
            }
        })
        .unwrap_or(0);

    match (meminfo_bytes > 0, cgroup_bytes > 0) {
        (true, true) => meminfo_bytes.min(cgroup_bytes),
        (true, false) => meminfo_bytes,
        (false, true) => cgroup_bytes,
        (false, false) => 0,
    }
}

#[cfg(target_os = "windows")]
fn read_total_memory_bytes() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut st: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    st.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut st) };
    if ok != 0 {
        st.ullTotalPhys
    } else {
        0
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn read_total_memory_bytes() -> u64 {
    0
}

#[cfg(target_os = "linux")]
fn read_child_pids(pid: u32) -> Vec<u32> {
    let task_dir = format!("/proc/{pid}/task");
    let Ok(entries) = fs::read_dir(&task_dir) else {
        return Vec::new();
    };
    let mut children = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path().join("children");
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for tok in text.split_whitespace() {
            if let Ok(cpid) = tok.parse::<u32>() {
                children.push(cpid);
            }
        }
    }
    children
}

#[cfg(target_os = "linux")]
fn collect_live_procs(root_pid: u32, page_size: u64) -> Vec<ProcSample> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut root_comm = String::new();

    visited.insert(root_pid);
    queue.push_back((root_pid, 0usize));

    while let Some((pid, depth)) = queue.pop_front() {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(content) = fs::read_to_string(&stat_path) else {
            continue;
        };
        let Some((comm, total_ticks, rss_pages)) = parse_proc_stat(&content) else {
            continue;
        };

        if depth == 0 {
            root_comm = comm.clone();
        } else if !is_tracked_child_comm(&comm, &root_comm) {
            continue;
        }

        let is_qemu = comm.to_ascii_lowercase().starts_with("qemu");
        let fallback_rss = rss_pages.saturating_mul(page_size);
        out.push(ProcSample {
            pid,
            total_ticks,
            rss_bytes: read_proc_pss_bytes(pid).unwrap_or(fallback_rss),
            is_qemu,
        });

        if depth < MAX_TREE_DEPTH {
            for cpid in read_child_pids(pid) {
                if visited.insert(cpid) {
                    queue.push_back((cpid, depth + 1));
                }
            }
        }
    }

    out
}

#[cfg(target_os = "windows")]
fn collect_live_procs(root_pid: u32, _page_size: u64) -> Vec<ProcSample> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn ft_to_u64(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
    }

    fn sample_handle(pid: u32, handle: windows_sys::Win32::Foundation::HANDLE, is_qemu: bool) -> Option<ProcSample> {
        let mut pmc: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ok_mem = unsafe { K32GetProcessMemoryInfo(handle, &mut pmc, pmc.cb) };
        let rss_bytes = if ok_mem != 0 {
            pmc.WorkingSetSize as u64
        } else {
            0
        };
        let mut c: FILETIME = unsafe { std::mem::zeroed() };
        let mut e: FILETIME = unsafe { std::mem::zeroed() };
        let mut k: FILETIME = unsafe { std::mem::zeroed() };
        let mut u: FILETIME = unsafe { std::mem::zeroed() };
        let ok_t = unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) };
        let total_ticks = if ok_t != 0 {
            ft_to_u64(k).saturating_add(ft_to_u64(u))
        } else {
            0
        };
        Some(ProcSample {
            pid,
            total_ticks,
            rss_bytes,
            is_qemu,
        })
    }

    let mut out = Vec::new();
    let self_pid = std::process::id();
    if root_pid == self_pid {
        if let Some(s) = sample_handle(self_pid, unsafe { GetCurrentProcess() }, false) {
            out.push(s);
        }
    } else {
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, root_pid) };
        if !h.is_null() {
            if let Some(s) = sample_handle(root_pid, h, false) {
                out.push(s);
            }
            unsafe { CloseHandle(h) };
        }
    }
    out
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn collect_live_procs(_root_pid: u32, _page_size: u64) -> Vec<ProcSample> {
    Vec::new()
}

fn collect_io_counters(snap: &WebSessionSnapshot) -> Vec<(String, u64, u64)> {
    if !snap.mounts.is_empty() {
        snap.mounts
            .iter()
            .map(|m| (m.mount_id.clone(), m.stats.read_bytes, m.stats.write_bytes))
            .collect()
    } else {
        vec![(
            "__agg__".to_string(),
            snap.stats.read_bytes,
            snap.stats.write_bytes,
        )]
    }
}

#[derive(Debug)]
pub struct ResourceSampler {
    prev_at: Option<Instant>,
    prev_cpu_ticks: HashMap<u32, u64>,
    prev_io_bytes: HashMap<String, (u64, u64)>,
    last_snapshot: ResourceUsageSnapshot,
    memory_total_bytes: u64,
    page_size: u64,
    clk_tck: f64,
    num_cpus: f64,
}

impl Default for ResourceSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceSampler {
    pub fn new() -> Self {
        Self {
            prev_at: None,
            prev_cpu_ticks: HashMap::new(),
            prev_io_bytes: HashMap::new(),
            last_snapshot: ResourceUsageSnapshot::default(),
            memory_total_bytes: read_total_memory_bytes(),
            page_size: read_page_size(),
            clk_tck: read_clk_tck(),
            num_cpus: read_num_cpus(),
        }
    }

    pub fn sample_for_snapshot(&mut self, snap: &WebSessionSnapshot) -> ResourceUsageSnapshot {
        let now = Instant::now();
        if let Some(prev_at) = self.prev_at {
            if now.saturating_duration_since(prev_at) < MIN_SAMPLE_INTERVAL {
                return self.last_snapshot;
            }
        }
        let procs = collect_live_procs(std::process::id(), self.page_size);
        let io_counters = collect_io_counters(snap);
        self.sample_with_data(now, &procs, &io_counters)
    }

    pub(crate) fn sample_with_data(
        &mut self,
        now: Instant,
        procs: &[ProcSample],
        io_counters: &[(String, u64, u64)],
    ) -> ResourceUsageSnapshot {
        if let Some(prev_at) = self.prev_at {
            if now.saturating_duration_since(prev_at) < MIN_SAMPLE_INTERVAL {
                return self.last_snapshot;
            }
        }

        let mut memory_rss_bytes = 0u64;
        let mut vm_running = false;
        let mut new_cpu_ticks = HashMap::with_capacity(procs.len());
        let mut delta_ticks = 0u64;

        for p in procs {
            memory_rss_bytes = memory_rss_bytes.saturating_add(p.rss_bytes);
            if p.is_qemu {
                vm_running = true;
            }
            new_cpu_ticks.insert(p.pid, p.total_ticks);
            let dt = match self.prev_cpu_ticks.get(&p.pid) {
                Some(&prev) => p.total_ticks.saturating_sub(prev),
                None => p.total_ticks,
            };
            delta_ticks = delta_ticks.saturating_add(dt);
        }

        let mut new_io_bytes = HashMap::with_capacity(io_counters.len());
        let mut delta_r = 0u64;
        let mut delta_w = 0u64;
        for (id, r, w) in io_counters {
            new_io_bytes.insert(id.clone(), (*r, *w));
            if let Some(&(pr, pw)) = self.prev_io_bytes.get(id) {
                delta_r = delta_r.saturating_add(r.saturating_sub(pr));
                delta_w = delta_w.saturating_add(w.saturating_sub(pw));
            }
        }

        let (cpu_pct_x10, io_read_bytes_per_sec, io_write_bytes_per_sec) =
            if let Some(prev_at) = self.prev_at {
                let dt = now.saturating_duration_since(prev_at).as_secs_f64();
                if dt > 0.0 {
                    let cpu_ratio = (delta_ticks as f64 / self.clk_tck) / (dt * self.num_cpus);
                    let cpu_x10 = (cpu_ratio * 1000.0).round().clamp(0.0, 1000.0) as u16;
                    let r_bps = (delta_r as f64 / dt).round().max(0.0) as u64;
                    let w_bps = (delta_w as f64 / dt).round().max(0.0) as u64;
                    (cpu_x10, r_bps, w_bps)
                } else {
                    (0, 0, 0)
                }
            } else {
                (0, 0, 0)
            };

        let out = ResourceUsageSnapshot {
            cpu_pct_x10,
            memory_rss_bytes,
            memory_total_bytes: self.memory_total_bytes,
            io_read_bytes_per_sec,
            io_write_bytes_per_sec,
            process_count: procs.len() as u32,
            vm_running,
        };

        self.prev_at = Some(now);
        self.prev_cpu_ticks = new_cpu_ticks;
        self.prev_io_bytes = new_io_bytes;
        self.last_snapshot = out;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_stat_handles_spaces_and_parens_in_comm() {
        // Construct fields 3..=24 (22 tokens after `) `):
        // idx 0=state, 1..=10=fields 4..=13, 11=utime(14), 12=stime(15), 13..=20=fields 16..=23, 21=rss(24)
        let stat = "12345 (qemu (x86 64)) S 1 1 1 0 -1 4194304 10 0 0 0 120 35 0 0 20 0 4 0 99 1000 256";
        let (comm, total_ticks, rss_pages) = parse_proc_stat(stat).expect("should parse stat");
        assert_eq!(comm, "qemu (x86 64)");
        assert_eq!(total_ticks, 155);
        assert_eq!(rss_pages, 256);

        assert!(parse_proc_stat("broken without parens").is_none());
        assert!(parse_proc_stat("1 (short) S 1 2").is_none());
    }

    #[test]
    fn is_tracked_child_comm_filters_unrelated_desktop_apps() {
        assert!(is_tracked_child_comm("anymacfs", "anymacfs"));
        assert!(is_tracked_child_comm("anymacfs-server", "anymacfs-server"));
        assert!(is_tracked_child_comm("qemu-system-x86", "anymacfs"));
        assert!(is_tracked_child_comm("fusermount3", "anymacfs"));
        assert!(is_tracked_child_comm("my-custom-bin", "my-custom-bin"));

        assert!(!is_tracked_child_comm("nautilus", "anymacfs"));
        assert!(!is_tracked_child_comm("dolphin", "anymacfs"));
        assert!(!is_tracked_child_comm("firefox", "anymacfs"));
        assert!(!is_tracked_child_comm("", "anymacfs"));
    }

    #[test]
    fn sampler_computes_cpu_memory_and_per_mount_io_rates_without_unmount_spike() {
        let mut sampler = ResourceSampler {
            prev_at: None,
            prev_cpu_ticks: HashMap::new(),
            prev_io_bytes: HashMap::new(),
            last_snapshot: ResourceUsageSnapshot::default(),
            memory_total_bytes: 16 * 1024 * 1024 * 1024,
            page_size: 4096,
            clk_tck: 100.0,
            num_cpus: 4.0,
        };

        let t0 = Instant::now();
        let p0 = vec![
            ProcSample {
                pid: 10,
                total_ticks: 500,
                rss_bytes: 64 * 1024 * 1024,
                is_qemu: false,
            },
            ProcSample {
                pid: 20,
                total_ticks: 1000,
                rss_bytes: 1024 * 1024 * 1024,
                is_qemu: true,
            },
        ];
        let io0 = vec![
            ("m-1".to_string(), 1000, 200),
            ("m-2".to_string(), 5000, 400),
        ];

        // First sample reports memory/process/vm_running immediately with zero rates.
        let s0 = sampler.sample_with_data(t0, &p0, &io0);
        assert_eq!(s0.cpu_pct_x10, 0);
        assert_eq!(s0.io_read_bytes_per_sec, 0);
        assert_eq!(s0.io_write_bytes_per_sec, 0);
        assert_eq!(s0.memory_rss_bytes, (64 + 1024) * 1024 * 1024);
        assert_eq!(s0.process_count, 2);
        assert!(s0.vm_running);

        // Within 400ms throttle window returns cached snapshot unchanged.
        let p_fast = vec![ProcSample {
            pid: 10,
            total_ticks: 9999,
            rss_bytes: 999,
            is_qemu: false,
        }];
        let s_fast = sampler.sample_with_data(t0 + Duration::from_millis(200), &p_fast, &[]);
        assert_eq!(s_fast, s0);

        // 1s later: m-2 unmounts while m-1 reads +2048 B and writes +512 B; no negative/spike rate.
        // Total delta ticks = (520-500) + (1180-1000) = 200 ticks = 2.0s CPU on 4 CPUs over 1.0s => 50.0% (500).
        let t1 = t0 + Duration::from_secs(1);
        let p1 = vec![
            ProcSample {
                pid: 10,
                total_ticks: 520,
                rss_bytes: 64 * 1024 * 1024,
                is_qemu: false,
            },
            ProcSample {
                pid: 20,
                total_ticks: 1180,
                rss_bytes: 1100 * 1024 * 1024,
                is_qemu: true,
            },
        ];
        let io1 = vec![("m-1".to_string(), 3048, 712)];
        let s1 = sampler.sample_with_data(t1, &p1, &io1);
        assert_eq!(s1.cpu_pct_x10, 500);
        assert_eq!(s1.memory_rss_bytes, (64 + 1100) * 1024 * 1024);
        assert_eq!(s1.io_read_bytes_per_sec, 2048);
        assert_eq!(s1.io_write_bytes_per_sec, 512);
        assert_eq!(s1.process_count, 2);
        assert!(s1.vm_running);

        // 1s later: QEMU exited, m-1 idle, new short-lived helper pid 30 adds 40 ticks => 10.0% (100).
        let t2 = t1 + Duration::from_secs(1);
        let p2 = vec![
            ProcSample {
                pid: 10,
                total_ticks: 520,
                rss_bytes: 40 * 1024 * 1024,
                is_qemu: false,
            },
            ProcSample {
                pid: 30,
                total_ticks: 40,
                rss_bytes: 4 * 1024 * 1024,
                is_qemu: false,
            },
        ];
        let s2 = sampler.sample_with_data(t2, &p2, &io1);
        assert_eq!(s2.cpu_pct_x10, 100);
        assert_eq!(s2.memory_rss_bytes, 44 * 1024 * 1024);
        assert_eq!(s2.io_read_bytes_per_sec, 0);
        assert_eq!(s2.io_write_bytes_per_sec, 0);
        assert_eq!(s2.process_count, 2);
        assert!(!s2.vm_running);
    }

    #[test]
    fn parse_smaps_rollup_pss_bytes_parses_kib_and_ignores_invalid() {
        let sample = "\
56526b122000-7ffe7000f000 ---p 00000000 00:00 0 [rollup]
Rss:              237692 kB
Pss:              135928 kB
Pss_Dirty:         66152 kB
";
        assert_eq!(parse_smaps_rollup_pss_bytes(sample), Some(135928 * 1024));
        assert_eq!(parse_smaps_rollup_pss_bytes("Rss: 1024 kB\n"), None);
        assert_eq!(parse_smaps_rollup_pss_bytes("Pss: bad kB\n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_proc_self_pss_is_positive_and_bounded_by_rss() {
        let pid = std::process::id();
        let page_size = read_page_size();
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).expect("read self stat");
        let (_, _, rss_pages) = parse_proc_stat(&stat).expect("parse self stat");
        let stat_rss_bytes = rss_pages.saturating_mul(page_size);
        if let Some(pss) = read_proc_pss_bytes(pid) {
            assert!(pss > 0);
            assert!(
                pss <= stat_rss_bytes + 8 * 1024 * 1024,
                "pss={pss} exceeded stat_rss={stat_rss_bytes} by >8 MiB"
            );
        }
    }

    #[test]
    fn live_proc_self_sample_reports_nonzero_memory_and_self_process() {
        let mut sampler = ResourceSampler::new();
        let snap = sampler.sample_with_data(
            Instant::now(),
            &collect_live_procs(std::process::id(), sampler.page_size),
            &[],
        );
        assert!(snap.memory_rss_bytes > 0);
        assert!(snap.process_count >= 1);
    }
}
