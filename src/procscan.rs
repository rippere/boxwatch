//! One /proc walk per tick, shared by game detection, the freeze list and the wallpaper check.
//! Replaces the 2-3 `pgrep -f` calls each script made every few seconds.

use std::fs;

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    pub comm: String,
    pub state: char,
    /// argv joined with spaces, the string `pgrep -f` matches against.
    pub cmdline: String,
}

/// (comm, state) from /proc/<pid>/stat. comm may itself contain spaces and parens.
pub fn parse_stat(raw: &[u8]) -> Option<(String, char)> {
    let s = String::from_utf8_lossy(raw);
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    if close < open {
        return None;
    }
    let state = s[close + 1..].trim_start().chars().next()?;
    Some((s[open + 1..close].to_string(), state))
}

pub fn join_cmdline(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).replace('\0', " ").trim_end().to_string()
}

pub fn scan() -> Vec<Proc> {
    let me = std::process::id();
    let mut out = Vec::with_capacity(800);
    let Ok(rd) = fs::read_dir("/proc") else { return out };
    for entry in rd.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(stat) = fs::read(format!("/proc/{pid}/stat")) else { continue };
        let Some((comm, state)) = parse_stat(&stat) else { continue };
        let cmdline = cmdline(pid).unwrap_or_default();
        out.push(Proc { pid, comm, state, cmdline });
    }
    out
}

pub fn cmdline(pid: u32) -> Option<String> {
    fs::read(format!("/proc/{pid}/cmdline")).ok().map(|b| join_cmdline(&b))
}

pub fn comm(pid: u32) -> Option<String> {
    fs::read(format!("/proc/{pid}/stat")).ok().and_then(|b| parse_stat(&b)).map(|(c, _)| c)
}

/// Target of /proc/<pid>/exe; the kernel appends " (deleted)" when the binary is gone.
pub fn exe(pid: u32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| p.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_handles_spaces_and_parens_in_comm() {
        assert_eq!(parse_stat(b"1234 (Web Content) S 1 2 3"), Some(("Web Content".into(), 'S')));
        assert_eq!(parse_stat(b"99 (a) b) T 1"), Some(("a) b".into(), 'T')));
        assert_eq!(parse_stat(b"garbage"), None);
    }

    #[test]
    fn cmdline_joins_like_pgrep() {
        assert_eq!(join_cmdline(b"java\0-jar\0x.jar\0"), "java -jar x.jar");
        assert_eq!(join_cmdline(b""), "");
    }

    #[test]
    fn scan_sees_this_machine() {
        let procs = scan();
        assert!(procs.iter().any(|p| p.pid == 1), "pid 1 must be visible");
        assert!(procs.iter().all(|p| p.pid != std::process::id()), "must skip itself");
    }
}
