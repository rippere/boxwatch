//! VRAM guard: warn and reclaim before the watched GPU runs out of memory (on NVIDIA,
//! running dry under a game ended in Xid 109 CTX SWITCH TIMEOUT hangs). The decision core is pure.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Crit,
}

pub fn classify(free: u64, warn: u64, crit: u64) -> Level {
    if free < crit {
        Level::Crit
    } else if free < warn {
        Level::Warn
    } else {
        Level::Ok
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Crit { free: u64, used: u64, peak: u64 },
    Warn { free: u64, used: u64 },
    Recovered { free: u64 },
}

#[derive(Debug)]
pub struct VramState {
    pub last: Level,
    pub peak: u64,
}

impl Default for VramState {
    fn default() -> Self {
        VramState { last: Level::Ok, peak: 0 }
    }
}

impl VramState {
    /// Only level CHANGES produce an event, so each alert fires once per episode.
    pub fn observe(&mut self, free: u64, used: u64, warn: u64, crit: u64) -> Option<Event> {
        self.peak = self.peak.max(used);
        let level = classify(free, warn, crit);
        if level == self.last {
            return None;
        }
        self.last = level;
        Some(match level {
            Level::Crit => Event::Crit { free, used, peak: self.peak },
            Level::Warn => Event::Warn { free, used },
            Level::Ok => Event::Recovered { free },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuProc {
    pub pid: u32,
    pub mib: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Orphan {
    pub pid: u32,
    pub mib: u64,
    pub comm: String,
    pub exe: String,
}

/// GPU clients holding >= `min_mib` whose binary was deleted from disk: a package replaced
/// underneath a still-running process (the case that prompted it: a WebKit renderer that
/// held 3.2 GB for 3 hours after an upgrade). Names in `protected` are never returned.
pub fn find_orphans(
    clients: &[GpuProc],
    min_mib: u64,
    protected: &[String],
    exe_of: impl Fn(u32) -> Option<String>,
    comm_of: impl Fn(u32) -> Option<String>,
) -> Vec<Orphan> {
    clients
        .iter()
        .filter(|c| c.mib >= min_mib)
        .filter_map(|c| {
            let exe = exe_of(c.pid)?;
            if !exe.ends_with("(deleted)") {
                return None;
            }
            let comm = comm_of(c.pid).unwrap_or_default();
            if protected.contains(&comm) {
                return None;
            }
            Some(Orphan { pid: c.pid, mib: c.mib, comm, exe })
        })
        .collect()
}

/// "name (N MiB)\n" for the biggest `n` clients (input is already biggest-first).
pub fn top_offenders(clients: &[GpuProc], n: usize, comm_of: impl Fn(u32) -> Option<String>) -> String {
    clients
        .iter()
        .take(n)
        .map(|c| format!("{} ({} MiB)\n", comm_of(c.pid).unwrap_or_else(|| format!("pid {}", c.pid)), c.mib))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_fire_once_per_level_change() {
        let mut s = VramState::default();
        assert_eq!(s.observe(5000, 7000, 1200, 600), None);
        assert_eq!(s.observe(1000, 11000, 1200, 600), Some(Event::Warn { free: 1000, used: 11000 }));
        assert_eq!(s.observe(900, 11100, 1200, 600), None);
        assert_eq!(s.observe(500, 11500, 1200, 600), Some(Event::Crit { free: 500, used: 11500, peak: 11500 }));
        assert_eq!(s.observe(4000, 8000, 1200, 600), Some(Event::Recovered { free: 4000 }));
        assert_eq!(s.peak, 11500);
    }

    #[test]
    fn thresholds_are_strict_less_than() {
        assert_eq!(classify(600, 1200, 600), Level::Warn);
        assert_eq!(classify(599, 1200, 600), Level::Crit);
        assert_eq!(classify(1200, 1200, 600), Level::Ok);
    }

    #[test]
    fn orphans_need_deleted_exe_size_and_unprotected_comm() {
        let clients = vec![
            GpuProc { pid: 1, mib: 3200 }, // deleted WebKit: orphan
            GpuProc { pid: 2, mib: 900 },  // deleted but compositor: protected
            GpuProc { pid: 3, mib: 50 },   // deleted but small
            GpuProc { pid: 4, mib: 800 },  // binary still on disk
            GpuProc { pid: 5, mib: 400 },  // exe unreadable (other user)
        ];
        let exe = |pid| match pid {
            1 => Some("/usr/lib/webkit2gtk/WebKitWebProcess (deleted)".to_string()),
            2 => Some("/usr/bin/Hyprland (deleted)".to_string()),
            3 => Some("/usr/bin/tiny (deleted)".to_string()),
            4 => Some("/usr/bin/firefox".to_string()),
            _ => None,
        };
        let comm = |pid| match pid {
            1 => Some("WebKitWebProces".to_string()),
            2 => Some("Hyprland".to_string()),
            _ => Some("x".to_string()),
        };
        let protected: Vec<String> = crate::config::DEFAULT_PROTECTED.iter().map(|s| s.to_string()).collect();
        let got = find_orphans(&clients, 100, &protected, exe, comm);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].pid, 1);
        // The size floor and the protected list are configurable.
        let got = find_orphans(&clients, 10, &[], exe, comm);
        assert_eq!(got.iter().map(|o| o.pid).collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    #[test]
    fn offenders_fall_back_to_pid() {
        let clients = vec![GpuProc { pid: 7, mib: 900 }, GpuProc { pid: 8, mib: 300 }, GpuProc { pid: 9, mib: 1 }];
        let s = top_offenders(&clients, 2, |pid| if pid == 7 { Some("game".into()) } else { None });
        assert_eq!(s, "game (900 MiB)\npid 8 (300 MiB)\n");
    }
}
