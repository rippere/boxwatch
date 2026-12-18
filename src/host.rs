//! Host readings for the black box: NVMe temperature, memory, load. Plain file reads.

use std::fs;
use std::path::Path;

/// (MemAvailable MiB, swap used MiB) from /proc/meminfo.
pub fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let (mut avail, mut total, mut free) = (None, None, None);
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let n = v.split_whitespace().next().and_then(|x| x.parse::<u64>().ok());
        match k.trim() {
            "MemAvailable" => avail = n,
            "SwapTotal" => total = n,
            "SwapFree" => free = n,
            _ => {}
        }
    }
    Some((avail? / 1024, total?.saturating_sub(free?) / 1024))
}

pub fn parse_load(text: &str) -> Option<f64> {
    text.split_whitespace().next()?.parse().ok()
}

fn mem() -> String {
    match fs::read_to_string("/proc/meminfo").ok().as_deref().and_then(parse_meminfo) {
        Some((a, s)) => format!("memavail={a}M swapused={s}M"),
        None => "mem=ERR".into(),
    }
}

fn load() -> String {
    fs::read_to_string("/proc/loadavg")
        .ok()
        .as_deref()
        .and_then(parse_load)
        .map(|l| format!("{l:.1}"))
        .unwrap_or_else(|| "ERR".into())
}

fn nvme_one(h: &Path) -> Option<String> {
    if fs::read_to_string(h.join("name")).ok()?.trim() != "nvme" {
        return None;
    }
    let dev = fs::canonicalize(h.join("device")).ok()?.file_name()?.to_string_lossy().into_owned();
    let mut inputs: Vec<String> = fs::read_dir(h)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("temp") && n.ends_with("_input"))
        .collect();
    inputs.sort();
    let max = inputs
        .iter()
        .filter_map(|n| fs::read_to_string(h.join(n)).ok()?.trim().parse::<i64>().ok())
        .map(|m| m.div_euclid(1000))
        .max()?;
    Some(format!("{dev}={max}C"))
}

fn nvme() -> String {
    let mut hw: Vec<_> = match fs::read_dir("/sys/class/hwmon") {
        Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    };
    hw.sort();
    let parts: Vec<String> = hw.iter().filter_map(|h| nvme_one(h)).collect();
    if parts.is_empty() {
        "nvme=none".into()
    } else {
        parts.join(" ")
    }
}

/// `nvme0=41C nvme1=38C memavail=9123M swapused=0M load=1.2`
pub fn snapshot() -> String {
    format!("{} {} load={}", nvme(), mem(), load())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_parses_like_crash_blackbox() {
        let t = "MemTotal: 32000000 kB\nMemAvailable:   10485760 kB\nSwapTotal: 4194304 kB\nSwapFree: 3145728 kB\n";
        assert_eq!(parse_meminfo(t), Some((10240, 1024)));
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn load_parses() {
        assert_eq!(parse_load("1.25 0.9 0.8 2/900 1234\n"), Some(1.25));
        assert_eq!(parse_load(""), None);
    }

    #[test]
    fn snapshot_has_all_fields_on_this_host() {
        let s = snapshot();
        assert!(s.contains("memavail=") && s.contains(" load="), "{s}");
    }
}
