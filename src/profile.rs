//! What a machine can tell the pool about itself, best effort and optional.
//!
//! Static facts (cores, memory, graphics) are read once; power state (mains or battery) is
//! re-read at most every 30 s. Everything comes from `sysctl`, `pmset`, `nvidia-smi` or `/proc` and
//! `/sys`, run as subprocesses or files, so no extra crate is needed. Anything that cannot be read
//! stays `None`. The owner can switch the whole thing off (`share_profile: false`), and the
//! My machine page shows exactly this structure.

use serde::{Deserialize, Serialize};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub cpu_cores: Option<usize>,
    #[serde(default)]
    pub ram_gb: Option<f64>,
    /// Graphics or accelerator name, if one was found.
    #[serde(default)]
    pub gpu: Option<String>,
    /// Dedicated graphics memory in GB (absent for unified memory).
    #[serde(default)]
    pub vram_gb: Option<f64>,
    /// Apple Silicon: the GPU shares the machine's memory.
    #[serde(default)]
    pub unified_memory: Option<bool>,
    /// `Some(true)` on mains power, `Some(false)` on battery, `None` when unknown (a desktop).
    #[serde(default)]
    pub on_ac: Option<bool>,
    #[serde(default)]
    pub battery_pct: Option<u8>,
    /// Memory a model could use right now, in GB: free graphics memory, else available RAM.
    #[serde(default)]
    pub free_gb: Option<f64>,
    /// Processor name, for example "Apple M2 Pro".
    #[serde(default)]
    pub chip: Option<String>,
    /// Free disk space where models are stored, in GB (a model download needs it).
    #[serde(default)]
    pub free_disk_gb: Option<f64>,
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    // these tools answer in milliseconds; do not wait on a stuck one
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t0.elapsed() < Duration::from_secs(3) => {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `pmset -g batt` output: first line says which source, a later line has the percentage.
pub fn parse_pmset(s: &str) -> (Option<bool>, Option<u8>) {
    let on_ac = if s.contains("'AC Power'") {
        Some(true)
    } else if s.contains("'Battery Power'") {
        Some(false)
    } else {
        None
    };
    let pct = s.split('%').next().and_then(|head| {
        head.rsplit(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|d| d.parse::<u8>().ok())
    });
    // a desktop reports no battery line at all
    (
        on_ac,
        s.contains("InternalBattery").then_some(pct).flatten(),
    )
}

/// `nvidia-smi --query-gpu=name,memory.total --format=csv,noheader,nounits`: first GPU.
pub fn parse_nvidia(s: &str) -> Option<(String, f64)> {
    let line = s.lines().next()?;
    let (name, mem) = line.rsplit_once(',')?;
    let mib: f64 = mem.trim().parse().ok()?;
    Some((
        name.trim().to_string(),
        (mib / 1024.0 * 10.0).round() / 10.0,
    ))
}

pub fn parse_meminfo_kb(s: &str) -> Option<f64> {
    s.lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse::<f64>().ok())
}

/// `vm_stat` (macOS): free, inactive and speculative pages are memory a model can take.
pub fn parse_vm_stat(s: &str) -> Option<f64> {
    let page: f64 = s
        .lines()
        .next()?
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let pages = |key: &str| -> f64 {
        s.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|r| r.trim().trim_end_matches('.').parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let n = pages("Pages free:") + pages("Pages inactive:") + pages("Pages speculative:");
    (n > 0.0).then(|| round1(n * page / 1024f64.powi(3)))
}

/// `MemAvailable` from /proc/meminfo, in kB.
pub fn parse_mem_available_kb(s: &str) -> Option<f64> {
    s.lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse::<f64>().ok())
}

/// `df -Pk <dir>` (macOS and Linux alike): the Available column of the data line, in GB.
pub fn parse_df_kb(s: &str) -> Option<f64> {
    let kb: f64 = s.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(round1(kb / 1024.0 / 1024.0))
}

/// First `model name` line of /proc/cpuinfo.
pub fn parse_cpu_model(s: &str) -> Option<String> {
    s.lines()
        .find_map(|l| l.strip_prefix("model name"))
        .and_then(|r| r.split_once(':'))
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Where Ollama keeps models: `OLLAMA_MODELS`, else `~/.ollama/models`.
fn models_dir() -> std::path::PathBuf {
    std::env::var_os("OLLAMA_MODELS")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".ollama/models"))
        })
        .unwrap_or_else(|| "/".into())
}

fn read_disk() -> Option<f64> {
    // the directory may not exist yet: ask about the nearest one that does
    let dir = models_dir();
    let dir = dir.ancestors().find(|d| d.exists())?;
    run("df", &["-Pk", dir.to_str()?]).and_then(|s| parse_df_kb(&s))
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn read_static() -> Profile {
    let mut p = Profile {
        cpu_cores: std::thread::available_parallelism().ok().map(|n| n.get()),
        ..Profile::default()
    };
    if cfg!(target_os = "macos") {
        p.ram_gb = run("sysctl", &["-n", "hw.memsize"])
            .and_then(|s| s.parse::<f64>().ok())
            .map(|b| round1(b / 1024f64.powi(3)));
        if let Some(brand) = run("sysctl", &["-n", "machdep.cpu.brand_string"]) {
            if brand.contains("Apple") {
                p.gpu = Some(format!("{brand} (built-in)"));
                p.unified_memory = Some(true);
            }
            p.chip = Some(brand);
        }
    } else {
        p.ram_gb = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| parse_meminfo_kb(&s))
            .map(|kb| round1(kb / 1024.0 / 1024.0));
        p.chip = std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|s| parse_cpu_model(&s));
        if let Some((name, gb)) = run(
            "nvidia-smi",
            &[
                "--query-gpu=name,memory.total",
                "--format=csv,noheader,nounits",
            ],
        )
        .and_then(|s| parse_nvidia(&s))
        {
            p.gpu = Some(name);
            p.vram_gb = Some(gb);
        }
    }
    p
}

type Power = (Option<bool>, Option<u8>);
/// When it was read, power state, free memory, free disk.
type Slow = (Instant, Power, Option<f64>, Option<f64>);

/// Memory a model could use now: free graphics memory if there is a discrete GPU, else available RAM.
fn read_free(has_vram: bool) -> Option<f64> {
    if has_vram
        && let Some(mib) = run(
            "nvidia-smi",
            &["--query-gpu=memory.free", "--format=csv,noheader,nounits"],
        )
        .and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<f64>().ok()))
    {
        return Some(round1(mib / 1024.0));
    }
    if cfg!(target_os = "macos") {
        return run("vm_stat", &[]).and_then(|s| parse_vm_stat(&s));
    }
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| parse_mem_available_kb(&s))
        .map(|kb| round1(kb / 1024.0 / 1024.0))
}

fn read_power() -> Power {
    if cfg!(target_os = "macos") {
        return run("pmset", &["-g", "batt"]).map_or((None, None), |s| parse_pmset(&s));
    }
    // Linux: any mains supply that is online, and the first battery's charge
    let dir = std::path::Path::new("/sys/class/power_supply");
    let (mut ac, mut pct, mut any_bat) = (None, None, false);
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let kind = std::fs::read_to_string(e.path().join("type")).unwrap_or_default();
        match kind.trim() {
            "Mains" => {
                let on = std::fs::read_to_string(e.path().join("online"))
                    .map(|s| s.trim() == "1")
                    .unwrap_or(false);
                ac = Some(ac.unwrap_or(false) || on);
            }
            "Battery" => {
                any_bat = true;
                pct = pct.or_else(|| {
                    std::fs::read_to_string(e.path().join("capacity"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u8>().ok())
                });
            }
            _ => {}
        }
    }
    // a machine with no battery is always on mains power: report unknown, not a claim
    (if any_bat { ac } else { None }, pct)
}

/// This machine's profile: static facts cached for the process, power state cached for 30 s.
pub fn current() -> Profile {
    static STATIC: OnceLock<Profile> = OnceLock::new();
    static POWER: Mutex<Option<Slow>> = Mutex::new(None);
    let mut p = STATIC.get_or_init(read_static).clone();
    let mut g = POWER.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = g
        .as_ref()
        .is_some_and(|(t, ..)| t.elapsed() < Duration::from_secs(30));
    if !fresh {
        *g = Some((
            Instant::now(),
            read_power(),
            read_free(p.vram_gb.is_some()),
            read_disk(),
        ));
    }
    if let Some((_, (ac, pct), free, disk)) = g.as_ref() {
        (p.on_ac, p.battery_pct, p.free_gb, p.free_disk_gb) = (*ac, *pct, *free, *disk);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmset_on_battery_and_on_mains() {
        let bat = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1234)\t63%; discharging; 4:12 remaining present: true";
        assert_eq!(parse_pmset(bat), (Some(false), Some(63)));
        let ac = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1234)\t100%; charged; 0:00 remaining present: true";
        assert_eq!(parse_pmset(ac), (Some(true), Some(100)));
        let desktop = "Now drawing from 'AC Power'";
        assert_eq!(parse_pmset(desktop), (Some(true), None));
        assert_eq!(parse_pmset("garbage"), (None, None));
    }

    #[test]
    fn nvidia_and_meminfo() {
        assert_eq!(
            parse_nvidia("NVIDIA GeForce RTX 4090, 24564\n"),
            Some(("NVIDIA GeForce RTX 4090".into(), 24.0))
        );
        assert_eq!(parse_nvidia("no devices"), None);
        assert_eq!(
            parse_meminfo_kb("MemTotal:       16384000 kB\nMemFree: 1 kB"),
            Some(16384000.0)
        );
    }

    #[test]
    fn free_memory_parsers() {
        let vm = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free:      100000.\nPages active:   5.\nPages inactive:  50000.\nPages speculative: 10000.\n";
        assert_eq!(parse_vm_stat(vm), Some(2.4));
        assert_eq!(parse_vm_stat("nonsense"), None);
        assert_eq!(
            parse_mem_available_kb("MemTotal: 9 kB\nMemAvailable:   2097152 kB\n"),
            Some(2097152.0)
        );
    }

    #[test]
    fn free_disk_from_df_on_macos_and_linux() {
        let mac = "Filesystem    1024-blocks      Used Available Capacity  Mounted on\n/dev/disk3s5   971350180 523401224 104857600    60%    /System/Volumes/Data\n";
        assert_eq!(parse_df_kb(mac), Some(100.0));
        let linux = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n/dev/nvme0n1p2   490690488 120000000 346000000      26% /\n";
        assert_eq!(parse_df_kb(linux), Some(330.0));
        assert_eq!(parse_df_kb("df: no such file"), None);
    }

    #[test]
    fn chip_name_from_proc_cpuinfo() {
        let info = "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: Intel(R) Core(TM) i7-8700 CPU @ 3.20GHz\ncpu MHz\t: 3200.0\nprocessor\t: 1\nmodel name\t: Intel(R) Core(TM) i7-8700 CPU @ 3.20GHz\n";
        assert_eq!(
            parse_cpu_model(info).as_deref(),
            Some("Intel(R) Core(TM) i7-8700 CPU @ 3.20GHz")
        );
        // some ARM boards list no model name
        assert_eq!(
            parse_cpu_model("processor\t: 0\nBogoMIPS\t: 108.00\n"),
            None
        );
    }

    #[test]
    fn this_machine_reports_something_or_nothing_without_panicking() {
        let p = current();
        assert!(p.cpu_cores.unwrap_or(1) >= 1);
        assert_eq!(current().cpu_cores, p.cpu_cores);
    }
}
