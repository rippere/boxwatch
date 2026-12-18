//! GPU readings straight from NVML (no nvidia-smi process per sample), on a worker thread:
//! a wedged GPU can stall only this thread, never the black box that must record it.

use std::collections::BTreeMap;
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::enums::device::UsedGpuMemory;
use nvml_wrapper::{Device, Nvml};

use crate::util::{self, Shared};
use crate::vram::GpuProc;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuDev {
    pub index: u32,
    pub bus_id: String,
    pub power_w: Option<f64>,
    pub temp_c: Option<u32>,
    pub util_pct: Option<u32>,
    pub mem_free_mib: Option<u64>,
    pub mem_used_mib: Option<u64>,
    /// Only filled for the watched GPU. Biggest first.
    pub procs: Vec<GpuProc>,
}

pub type GpuSnap = Result<Vec<GpuDev>, String>;

const MIB: u64 = 1024 * 1024;

pub fn bus_eq(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Is this the GPU the VRAM guard watches? By bus id when one is configured, else index 0.
pub fn is_target(index: u32, bus_id: &str, want_bus: Option<&str>) -> bool {
    match want_bus {
        Some(b) => bus_eq(bus_id, b),
        None => index == 0,
    }
}

/// The watched GPU out of a sample, if present.
pub fn pick(devs: Vec<GpuDev>, want_bus: Option<&str>) -> Option<GpuDev> {
    devs.into_iter().find(|d| is_target(d.index, &d.bus_id, want_bus))
}

/// How the watched GPU is named in messages.
pub fn describe_target(want_bus: Option<&str>) -> String {
    want_bus.map(str::to_string).unwrap_or_else(|| "index 0".into())
}

/// Same shape as crash-blackbox: `gpu0=35.12W/45C/3% gpu1=...`.
pub fn format_devs(devs: &[GpuDev]) -> String {
    if devs.is_empty() {
        return "gpu=none".into();
    }
    let na = || "[N/A]".to_string();
    devs.iter()
        .map(|d| {
            let p = d.power_w.map(|w| format!("{w:.2}")).unwrap_or_else(na);
            let t = d.temp_c.map(|v| v.to_string()).unwrap_or_else(na);
            let u = d.util_pct.map(|v| v.to_string()).unwrap_or_else(na);
            format!("gpu{}={p}W/{t}C/{u}%", d.index)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Keep the black-box line space-separated.
pub fn token(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join("_")
}

pub struct GpuReader {
    nvml: Option<Nvml>,
    err: String,
    retry_at: Option<Instant>,
}

impl GpuReader {
    pub fn new() -> Self {
        GpuReader { nvml: None, err: "not initialised".into(), retry_at: None }
    }

    fn ready(&mut self) -> bool {
        if self.nvml.is_some() {
            return true;
        }
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return false;
        }
        match Nvml::init() {
            Ok(n) => {
                self.nvml = Some(n);
                true
            }
            Err(e) => {
                self.err = format!("nvml init: {e}");
                self.retry_at = Some(Instant::now() + Duration::from_secs(30));
                false
            }
        }
    }

    /// Read every GPU; client processes are listed for the watched one only.
    pub fn sample(&mut self, want_bus: Option<&str>) -> GpuSnap {
        if !self.ready() {
            return Err(self.err.clone());
        }
        let Some(nvml) = self.nvml.as_ref() else { return Err(self.err.clone()) };
        let count = match nvml.device_count() {
            Ok(c) => c,
            Err(e) => {
                // Driver reload or lost GPU: drop the handle so the next sample re-initialises.
                self.err = format!("device_count: {e}");
                self.nvml = None;
                return Err(self.err.clone());
            }
        };
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            // One dead card must not hide the healthy one: report it as all [N/A].
            let Ok(d) = nvml.device_by_index(i) else {
                out.push(GpuDev { index: i, ..Default::default() });
                continue;
            };
            let bus_id = d.pci_info().map(|p| p.bus_id).unwrap_or_default();
            let mem = d.memory_info().ok();
            let procs = if is_target(i, &bus_id, want_bus) { collect_procs(&d) } else { Vec::new() };
            out.push(GpuDev {
                index: i,
                power_w: d.power_usage().ok().map(|mw| f64::from(mw) / 1000.0),
                temp_c: d.temperature(TemperatureSensor::Gpu).ok(),
                util_pct: d.utilization_rates().ok().map(|u| u.gpu),
                mem_free_mib: mem.as_ref().map(|m| m.free / MIB),
                mem_used_mib: mem.as_ref().map(|m| m.used / MIB),
                bus_id,
                procs,
            });
        }
        Ok(out)
    }
}

/// Graphics + compute clients, deduped by pid, biggest first (what `nvidia-smi -q -d PIDS` lists).
fn collect_procs(d: &Device) -> Vec<GpuProc> {
    let mut by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    for list in [d.running_graphics_processes(), d.running_compute_processes()].into_iter().flatten() {
        for p in list {
            let mib = match p.used_gpu_memory {
                UsedGpuMemory::Used(b) => b / MIB,
                UsedGpuMemory::Unavailable => 0,
            };
            let e = by_pid.entry(p.pid).or_insert(0);
            *e = (*e).max(mib);
        }
    }
    let mut v: Vec<GpuProc> = by_pid.into_iter().map(|(pid, mib)| GpuProc { pid, mib }).collect();
    v.sort_by_key(|p| std::cmp::Reverse(p.mib));
    v
}

/// The GPU worker. `fresh()` asks for a reading now (black box); `cached()` returns the
/// latest one (guards). The worker also samples on its own every 5 s.
pub struct GpuService {
    req: SyncSender<SyncSender<GpuSnap>>,
    cache: Shared<GpuSnap>,
}

impl GpuService {
    pub fn spawn(want_bus: Option<String>) -> GpuService {
        let (req, rx) = sync_channel::<SyncSender<GpuSnap>>(1);
        let cache: Shared<GpuSnap> = Arc::new(Mutex::new(None));
        let c = cache.clone();
        thread::Builder::new()
            .name("gpu".into())
            .spawn(move || {
                let mut r = GpuReader::new();
                loop {
                    let reply = match rx.recv_timeout(Duration::from_secs(5)) {
                        Ok(tx) => Some(tx),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    if reply.is_none() && util::get(&c).is_some_and(|(age, _)| age < 4) {
                        continue;
                    }
                    let snap = r.sample(want_bus.as_deref());
                    util::put(&c, snap.clone());
                    if let Some(tx) = reply {
                        let _ = tx.try_send(snap);
                    }
                }
            })
            .expect("spawn gpu thread");
        GpuService { req, cache }
    }

    /// A reading taken now, or a `gpu=STALL(...)` token if the worker is stuck.
    pub fn fresh(&self, timeout: Duration) -> Result<GpuSnap, String> {
        let (tx, rx) = sync_channel(1);
        if self.req.try_send(tx).is_err() {
            return Err(self.stall("busy"));
        }
        rx.recv_timeout(timeout).map_err(|_| self.stall("timeout"))
    }

    fn stall(&self, why: &str) -> String {
        match util::get(&self.cache) {
            Some((age, _)) => format!("gpu=STALL({why},last={age}s)"),
            None => format!("gpu=STALL({why})"),
        }
    }

    pub fn cached(&self) -> Option<(u64, GpuSnap)> {
        util::get(&self.cache)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_matches_crash_blackbox() {
        let devs = vec![
            GpuDev { index: 0, power_w: Some(35.123), temp_c: Some(45), util_pct: Some(3), ..Default::default() },
            GpuDev { index: 1, ..Default::default() },
        ];
        assert_eq!(format_devs(&devs), "gpu0=35.12W/45C/3% gpu1=[N/A]W/[N/A]C/[N/A]%");
        assert_eq!(format_devs(&[]), "gpu=none");
    }

    #[test]
    fn bus_ids_compare_loosely() {
        assert!(bus_eq("00000000:4A:00.0", "00000000:4a:00.0 "));
        assert!(!bus_eq("00000000:41:00.0", "00000000:01:00.0"));
    }

    #[test]
    fn target_is_by_bus_id_or_index_zero() {
        let devs = vec![
            GpuDev { index: 0, bus_id: "00000000:01:00.0".into(), ..Default::default() },
            GpuDev { index: 1, bus_id: "00000000:41:00.0".into(), ..Default::default() },
        ];
        assert_eq!(pick(devs.clone(), None).map(|d| d.index), Some(0));
        assert_eq!(pick(devs.clone(), Some("00000000:41:00.0")).map(|d| d.index), Some(1));
        assert_eq!(pick(devs, Some("00000000:99:00.0")), None);
        assert!(pick(Vec::new(), None).is_none(), "no GPU (e.g. a CI runner) is not a panic");
        assert_eq!(describe_target(None), "index 0");
    }

    #[test]
    fn token_strips_spaces() {
        assert_eq!(token("GPU is lost"), "GPU_is_lost");
    }
}
