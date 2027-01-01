//! Measuring what a running app (and the machine) is using.
//!
//! CPU is always computed from the *change* in cumulative CPU time between two samples, divided
//! by the wall time between them: `ps`'s own `%cpu` column is a decayed or lifetime average and
//! says little about the last minute. The first sample of an instance therefore has no CPU
//! value (`None`), never a misleading 0.

/// What one running instance used when it was sampled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InstanceStats {
    /// Percent of one core over the interval since the previous sample (100 = one full core).
    pub cpu_percent: Option<f64>,
    pub mem_bytes: u64,
}

/// Cumulative CPU time in seconds from `ps`'s `time` column. Handles both layouts:
/// Linux `[DD-]HH:MM:SS` and macOS `[HH:]MM:SS.ss` / `MM:SS.ss`.
pub fn parse_cpu_time(s: &str) -> Option<f64> {
    let s = s.trim();
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().ok()?, r),
        None => (0.0, s),
    };
    let mut total = 0.0;
    let mut parts = 0;
    for part in rest.split(':') {
        total = total * 60.0 + part.parse::<f64>().ok()?;
        parts += 1;
    }
    (1..=3).contains(&parts).then_some(days * 86_400.0 + total)
}

/// Sum CPU seconds and resident memory over every process in group `pgid`, from
/// `ps -axo pgid=,rss=,time=` output. `None` if the group has no processes.
pub fn sum_group(ps_output: &str, pgid: i32) -> Option<(f64, u64)> {
    let mut found = false;
    let (mut cpu, mut rss_kb) = (0.0, 0u64);
    for line in ps_output.lines() {
        let mut f = line.split_whitespace();
        let (Some(g), Some(rss), Some(time)) = (f.next(), f.next(), f.next()) else { continue };
        if g.parse::<i32>().ok() != Some(pgid) {
            continue;
        }
        if let (Ok(rss), Some(secs)) = (rss.parse::<u64>(), parse_cpu_time(time)) {
            found = true;
            cpu += secs;
            rss_kb += rss;
        }
    }
    found.then_some((cpu, rss_kb * 1024))
}

/// Percent of one core used between two cumulative readings. Exiting processes can make the
/// total go backwards; that is clamped to zero rather than reported as negative load.
pub fn cpu_percent(prev_cpu_secs: f64, cpu_secs: f64, wall_secs: f64) -> Option<f64> {
    (wall_secs > 0.0).then(|| ((cpu_secs - prev_cpu_secs).max(0.0) / wall_secs) * 100.0)
}

/// `usage_usec` from a cgroup v2 `cpu.stat` file.
pub fn parse_cpu_stat(text: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse().ok())
}

/// Used-memory percent from `/proc/meminfo` (`MemTotal` and `MemAvailable`).
pub fn parse_meminfo(text: &str) -> Option<f64> {
    let kb = |key: &str| -> Option<f64> {
        text.lines().find_map(|l| l.strip_prefix(key)?.trim().trim_end_matches("kB").trim().parse().ok())
    };
    let (total, available) = (kb("MemTotal:")?, kb("MemAvailable:")?);
    (total > 0.0).then(|| ((total - available) / total * 100.0).clamp(0.0, 100.0))
}

/// The machine's memory in MB, from `/proc/meminfo`.
pub fn parse_total_memory_mb(text: &str) -> Option<u32> {
    let kb: u64 = text.lines().find_map(|l| l.strip_prefix("MemTotal:")?.trim().trim_end_matches("kB").trim().parse().ok())?;
    u32::try_from(kb / 1024).ok()
}

/// The machine's memory in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MachineMemory {
    pub total: u64,
    /// What programs can still get without swapping, as the kernel sees it: files it only keeps in
    /// memory to be faster count as free.
    pub available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

pub fn parse_machine_memory(text: &str) -> Option<MachineMemory> {
    let bytes = |key: &str| -> Option<u64> {
        let kb: u64 = text.lines().find_map(|l| l.strip_prefix(key)?.trim().trim_end_matches("kB").trim().parse().ok())?;
        Some(kb * 1024)
    };
    Some(MachineMemory {
        total: bytes("MemTotal:")?,
        available: bytes("MemAvailable:")?,
        swap_total: bytes("SwapTotal:").unwrap_or(0),
        swap_free: bytes("SwapFree:").unwrap_or(0),
    })
}

/// What a cgroup's processes need, in bytes: with what is in swap, and without files that the kernel
/// only keeps in memory to be faster. Those it gives up before anything runs out of memory, so
/// `memory.current` alone makes an app that reads or writes files look far bigger than it is.
pub fn cgroup_memory(dir: &std::path::Path) -> Option<u64> {
    let read = |file: &str| std::fs::read_to_string(dir.join(file)).ok();
    let number = |file: &str| read(file)?.trim().parse::<u64>().ok();
    Some(needed_memory(number("memory.current")?, number("memory.swap.current").unwrap_or(0), &read("memory.stat")?))
}

fn needed_memory(current: u64, swap: u64, stat: &str) -> u64 {
    let given_up: u64 = stat
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(key, _)| matches!(*key, "active_file" | "inactive_file" | "slab_reclaimable"))
        .filter_map(|(_, n)| n.trim().parse::<u64>().ok())
        .sum();
    current.saturating_sub(given_up) + swap
}

/// The machine as a whole.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostSample {
    /// One-minute load average as a percent of the CPU count (100 = every core busy).
    pub load_pct: f64,
    /// `None` where it cannot be measured (macOS): an unknown value must never raise an alert.
    pub mem_used_pct: Option<f64>,
    pub disk_used_pct: f64,
}

pub fn host_sample(data_dir: &std::path::Path) -> Option<HostSample> {
    let mut load = [0.0f64; 1];
    // SAFETY: `load` has room for the one sample requested.
    if unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } < 1 {
        return None;
    }
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
    let mem_used_pct = if cfg!(target_os = "linux") {
        std::fs::read_to_string("/proc/meminfo").ok().and_then(|t| parse_meminfo(&t))
    } else {
        None
    };
    Some(HostSample {
        load_pct: load[0] / cpus * 100.0,
        mem_used_pct,
        disk_used_pct: disk_used_pct(data_dir)?,
    })
}

fn statvfs(path: &std::path::Path) -> Option<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a valid path and `st` is a properly sized out-parameter.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0).then_some(st)
}

/// Bytes an unprivileged process could still write on the disk holding `path`: what is reserved
/// for root does not count, because builds do not run as root.
pub fn disk_free_bytes(path: &std::path::Path) -> Option<u64> {
    let st = statvfs(path)?;
    #[allow(clippy::unnecessary_cast)] // the field widths differ between Linux and macOS
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

/// The size of the disk holding `path`, and what is free on it as in [`disk_free_bytes`].
pub fn disk_bytes(path: &std::path::Path) -> Option<(u64, u64)> {
    let st = statvfs(path)?;
    #[allow(clippy::unnecessary_cast)] // the field widths differ between Linux and macOS
    Some(((st.f_blocks as u64).saturating_mul(st.f_frsize as u64), disk_free_bytes(path)?))
}

fn disk_used_pct(path: &std::path::Path) -> Option<f64> {
    let st = statvfs(path)?;
    let blocks = st.f_blocks as f64;
    let available = st.f_bavail as f64;
    (blocks > 0.0).then(|| ((blocks - available) / blocks * 100.0).clamp(0.0, 100.0))
}

/// This process's own cumulative CPU seconds and current resident memory, so the dashboard can
/// show what rhinoserve itself costs.
pub fn self_stats() -> Option<(f64, u64)> {
    // SAFETY: `ru` is a valid out-parameter for getrusage.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
        return None;
    }
    let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    Some((secs(ru.ru_utime) + secs(ru.ru_stime), own_rss_bytes()?))
}

#[cfg(target_os = "linux")]
fn own_rss_bytes() -> Option<u64> {
    // /proc/self/statm: size resident shared ... in pages.
    let pages: u64 = std::fs::read_to_string("/proc/self/statm").ok()?.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    Some(pages * page)
}

#[cfg(target_os = "macos")]
fn own_rss_bytes() -> Option<u64> {
    // SAFETY: `info` is a valid, correctly sized out-parameter for PROC_PIDTASKINFO.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(std::process::id() as libc::c_int, libc::PROC_PIDTASKINFO, 0, (&mut info as *mut libc::proc_taskinfo).cast(), size)
    };
    (n == size).then_some(info.pti_resident_size)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn own_rss_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cpu_time_in_linux_and_macos_layouts() {
        // Linux procps: HH:MM:SS, with a day prefix once past 24 hours.
        assert_eq!(parse_cpu_time("00:00:07"), Some(7.0));
        assert_eq!(parse_cpu_time("01:02:03"), Some(3723.0));
        assert_eq!(parse_cpu_time("2-00:00:01"), Some(172_801.0));
        // macOS: MM:SS.ss, or H:MM:SS.ss.
        assert_eq!(parse_cpu_time("0:00.05"), Some(0.05));
        assert_eq!(parse_cpu_time("12:34.50"), Some(754.5));
        assert_eq!(parse_cpu_time("1:02:03.25"), Some(3723.25));
        assert_eq!(parse_cpu_time(" 0:01.00 "), Some(1.0));
        for bad in ["", "abc", "1:2:3:4", "::", "x-1:00"] {
            assert_eq!(parse_cpu_time(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn sums_one_process_group_only() {
        let ps = "  100  2048  0:01.50\n  100  4096  0:00.50\n  200  9999  9:59.00\n  garbage line\n  100   not-a-number  0:01.00\n";
        let (cpu, mem) = sum_group(ps, 100).unwrap();
        assert_eq!(cpu, 2.0);
        assert_eq!(mem, (2048 + 4096) * 1024, "rss is reported in KiB by ps");
        assert_eq!(sum_group(ps, 200).unwrap().0, 599.0);
        assert!(sum_group(ps, 300).is_none(), "an absent group is None, not zero");
        assert!(sum_group("", 100).is_none());
    }

    #[test]
    fn cpu_is_a_delta_over_wall_time_never_negative() {
        assert_eq!(cpu_percent(10.0, 11.0, 2.0), Some(50.0), "1s of CPU in 2s of wall time = half a core");
        assert_eq!(cpu_percent(10.0, 12.0, 1.0), Some(200.0), "two cores busy");
        assert_eq!(cpu_percent(10.0, 9.0, 1.0), Some(0.0), "a process exiting must not give negative load");
        assert_eq!(cpu_percent(1.0, 2.0, 0.0), None);
    }

    #[test]
    fn parses_cgroup_and_meminfo_files() {
        let stat = "usage_usec 1234567\nuser_usec 1000000\nsystem_usec 234567\nnr_periods 0\n";
        assert_eq!(parse_cpu_stat(stat), Some(1_234_567));
        assert_eq!(parse_cpu_stat("user_usec 5\n"), None);
        let mem = "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    4000000 kB\n";
        assert_eq!(parse_meminfo(mem), Some(75.0));
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None, "no MemAvailable: unknown, not zero");
        assert_eq!(parse_meminfo(""), None);
        assert_eq!(parse_total_memory_mb("MemFree: 5 kB\nMemTotal:        2014204 kB\n"), Some(1966));
        assert_eq!(parse_total_memory_mb(""), None);
    }

    #[test]
    fn files_kept_in_memory_do_not_count_as_needed_and_swap_does() {
        let text = "MemTotal: 1000000 kB\nMemFree: 50000 kB\nMemAvailable: 400000 kB\nSwapTotal: 2097148 kB\nSwapFree: 2000000 kB\n";
        let m = parse_machine_memory(text).unwrap();
        assert_eq!((m.total, m.available, m.swap_total, m.swap_free), (1_024_000_000, 409_600_000, 2_147_479_552, 2_048_000_000));
        assert_eq!(parse_machine_memory("MemTotal: 1 kB\n"), None, "no MemAvailable: unknown, not zero");

        let stat = "anon 100\nfile 700\nshmem 50\ninactive_file 400\nactive_file 250\nslab_reclaimable 30\nslab 40\n";
        assert_eq!(needed_memory(900, 60, stat), 280, "without 680 of files, with 60 of swap");
        assert_eq!(needed_memory(100, 0, stat), 0, "the files are read a moment later than the sum, and may be more by then");
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(cgroup_memory(dir.path()), None, "a unit that is gone is unknown, not zero");
    }

    #[test]
    fn a_process_can_see_its_own_footprint() {
        let (cpu0, rss) = self_stats().expect("getrusage and the platform's RSS source work here");
        assert!(rss > 1_000_000, "a running test binary uses more than 1 MB: {rss}");
        // Burn a little CPU; cumulative CPU time must not go backwards and should move.
        let mut x = 0u64;
        for i in 0..40_000_000u64 {
            x = x.wrapping_add(i ^ (x >> 3));
        }
        std::hint::black_box(x);
        let (cpu1, _) = self_stats().unwrap();
        assert!(cpu1 > cpu0, "cpu time advanced: {cpu0} -> {cpu1}");
    }

    #[test]
    fn the_host_can_be_sampled() {
        let s = host_sample(std::path::Path::new("/")).expect("load average and statvfs work here");
        assert!(s.load_pct >= 0.0);
        assert!(disk_free_bytes(std::path::Path::new("/")).is_some());
        assert!(disk_free_bytes(std::path::Path::new("/nonexistent")).is_none());
        assert!((0.0..=100.0).contains(&s.disk_used_pct) && s.disk_used_pct > 0.0, "{s:?}");
        if let Some(m) = s.mem_used_pct {
            assert!((0.0..=100.0).contains(&m));
        }
    }
}
