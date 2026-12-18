//! Everything boxwatch can DO, as data. In shadow mode an Action is only logged.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::config::{parse_http_url, Config};
use crate::{procscan, util};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    User,
    System,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    WallpaperPause,
    WallpaperResume,
    Stop(Scope, String),
    Start(Scope, String),
    /// Hybrid mode: start a system unit if something else stopped it.
    KeepUp(String),
    Freeze(u32),
    Thaw(u32),
    /// Run the configured resume command (detached).
    ResumeHook,
    Notify {
        urgency: &'static str,
        title: String,
        body: String,
    },
    /// SIGTERM a GPU orphan, only if /proc/<pid>/exe still equals `exe`.
    Kill {
        pid: u32,
        exe: String,
    },
}

/// Wording matches the replaced scripts' log lines so journals stay greppable.
pub fn describe(a: &Action) -> String {
    match a {
        Action::WallpaperPause => "paused  animated wallpaper".into(),
        Action::WallpaperResume => "resumed animated wallpaper".into(),
        Action::Stop(Scope::User, u) => format!("paused (user)   {u}"),
        Action::Stop(Scope::System, u) => format!("stopped (system) {u}"),
        Action::Start(Scope::User, u) => format!("resumed (user)   {u}"),
        Action::Start(Scope::System, u) => format!("started (system) {u}"),
        Action::KeepUp(u) => format!("kept up (system) {u} (hybrid)"),
        Action::Freeze(p) => format!("froze   pid {p}"),
        Action::Thaw(p) => format!("thawed  pid {p}"),
        Action::ResumeHook => "resume command dispatched".into(),
        Action::Notify { urgency, title, .. } => format!("notify [{urgency}] {title}"),
        Action::Kill { pid, exe } => format!("reaped orphan pid={pid} exe={exe}"),
    }
}

pub struct Executor {
    pub wallpaper: Option<PathBuf>,
    /// Freeze/Thaw only signal pids whose command line still contains this.
    pub freeze_pattern: Option<String>,
    pub resume_command: Option<PathBuf>,
    pub resume_wait_url: Option<String>,
}

impl Executor {
    pub fn from_config(cfg: &Config) -> Executor {
        let f = &cfg.game.freeze;
        Executor {
            wallpaper: cfg.game.wallpaper.command.clone(),
            freeze_pattern: f.cmdline_contains.clone(),
            resume_command: f.resume_command.clone(),
            resume_wait_url: f.resume_wait_url.clone(),
        }
    }

    /// Perform (live) or just log (shadow). Returns whether it succeeded; shadow counts as success.
    pub fn run(&self, module: &str, live: bool, a: &Action) -> bool {
        if !live {
            util::decide(module, false, &format!("would {}", describe(a)));
            return true;
        }
        let ok = self.perform(a);
        let msg = if ok { describe(a) } else { format!("FAILED {}", describe(a)) };
        util::decide(module, true, &msg);
        ok
    }

    fn perform(&self, a: &Action) -> bool {
        let unit_timeout = Duration::from_secs(120);
        match a {
            Action::WallpaperPause => self.wallpaper_cmd("pause"),
            Action::WallpaperResume => self.wallpaper_cmd("resume"),
            Action::Stop(scope, u) => systemctl(*scope, "stop", u, unit_timeout),
            Action::Start(scope, u) => systemctl(*scope, "start", u, unit_timeout),
            Action::KeepUp(u) => systemctl(Scope::System, "start", u, unit_timeout),
            Action::Freeze(pid) => self.signal_frozen(*pid, libc::SIGSTOP),
            Action::Thaw(pid) => self.signal_frozen(*pid, libc::SIGCONT),
            Action::ResumeHook => self.spawn_resume_hook(),
            Action::Notify { urgency, title, body } => util::run_ok(
                "notify-send",
                &["-a", "boxwatch", "-u", urgency, "-i", "gpu-card", "--", title, body],
                Duration::from_secs(5),
            ),
            Action::Kill { pid, exe } => {
                // Re-check right before the kill so a reused pid is never hit.
                if procscan::exe(*pid).as_deref() != Some(exe.as_str()) {
                    return false;
                }
                // SAFETY: plain kill(2) on a pid we just re-verified.
                unsafe { libc::kill(*pid as libc::pid_t, libc::SIGTERM) == 0 }
            }
        }
    }

    fn wallpaper_cmd(&self, verb: &str) -> bool {
        match &self.wallpaper {
            Some(p) => util::run_ok(&p.to_string_lossy(), &[verb], Duration::from_secs(30)),
            None => false,
        }
    }

    /// Signal a pid only if its command line still matches the freeze pattern (pid-reuse guard).
    fn signal_frozen(&self, pid: u32, sig: libc::c_int) -> bool {
        let Some(pat) = self.freeze_pattern.as_deref().filter(|p| !p.is_empty()) else { return false };
        match procscan::cmdline(pid) {
            // SAFETY: plain kill(2) on a pid we just re-verified.
            Some(c) if c.contains(pat) => unsafe { libc::kill(pid as libc::pid_t, sig) == 0 },
            _ => false,
        }
    }

    /// E.g. process work queued while a paused service was down, once it answers again.
    /// Detached so the guard loop never blocks; the command should be idempotent.
    fn spawn_resume_hook(&self) -> bool {
        let Some(bin) = self.resume_command.clone() else { return false };
        let wait = self.resume_wait_url.clone();
        let spawned = thread::Builder::new().name("resume-hook".into()).spawn(move || {
            if let Some(url) = wait {
                for _ in 0..90 {
                    if http_ok(&url) {
                        break;
                    }
                    thread::sleep(Duration::from_secs(2));
                }
            }
            let child = Command::new("sh")
                .args(["-c", "exec \"$0\" 2>&1"])
                .arg(&bin)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn();
            match child {
                Ok(mut c) => {
                    if let Some(out) = c.stdout.take() {
                        for line in BufReader::new(out).lines().map_while(Result::ok) {
                            util::log("game", &format!("[resume] {line}"));
                        }
                    }
                    let _ = c.wait();
                }
                Err(e) => util::log("game", &format!("[resume] could not start: {e}")),
            }
        });
        if let Err(e) = spawned {
            util::log("game", &format!("[resume] thread spawn failed: {e}"));
            return false;
        }
        true
    }
}

/// Does a plain `GET` on an http:// URL answer 2xx within ~2 s? No HTTP client dependency:
/// this only ever probes a local service's health endpoint.
pub fn http_ok(url: &str) -> bool {
    let Some((hostport, path)) = parse_http_url(url) else { return false };
    let Some(addr) = hostport.to_socket_addrs().ok().and_then(|mut a| a.next()) else { return false };
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let host = hostport.rsplit_once(':').map(|(h, _)| h).unwrap_or(&hostport);
    if s.write_all(format!("GET {path} HTTP/1.0\r\nHost: {host}\r\n\r\n").as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 32];
    let n = s.read(&mut buf).unwrap_or(0);
    status_is_2xx(&String::from_utf8_lossy(&buf[..n]))
}

fn status_is_2xx(head: &str) -> bool {
    head.starts_with("HTTP/1.") && head.split_whitespace().nth(1).is_some_and(|c| c.len() == 3 && c.starts_with('2'))
}

fn systemctl(scope: Scope, verb: &str, unit: &str, timeout: Duration) -> bool {
    match scope {
        Scope::User => util::run_ok("systemctl", &["--user", verb, "--", unit], timeout),
        Scope::System => util::run_ok("systemctl", &[verb, "--", unit], timeout),
    }
}

/// One `systemctl is-active u1 u2 ...` call instead of one per unit. Raw state strings.
pub fn unit_states(scope: Scope, units: &[String]) -> Vec<(String, String)> {
    if units.is_empty() {
        return Vec::new();
    }
    let mut args: Vec<&str> = Vec::with_capacity(units.len() + 2);
    if scope == Scope::User {
        args.push("--user");
    }
    args.push("is-active");
    args.push("--");
    args.extend(units.iter().map(String::as_str));
    let text = util::run_timeout("systemctl", &args, Duration::from_secs(10))
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    parse_states(units, &text)
}

pub fn parse_states(units: &[String], text: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    units
        .iter()
        .enumerate()
        .map(|(i, u)| (u.clone(), lines.get(i).map(|l| l.trim().to_string()).unwrap_or_else(|| "unknown".into())))
        .collect()
}

pub fn active_states(scope: Scope, units: &[String]) -> Vec<(String, bool)> {
    unit_states(scope, units).into_iter().map(|(u, s)| (u, s == "active")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex() -> Executor {
        Executor {
            wallpaper: Some("/nonexistent".into()),
            freeze_pattern: Some("x".into()),
            resume_command: None,
            resume_wait_url: None,
        }
    }

    #[test]
    fn states_pair_with_units_in_order() {
        let units = vec!["a.service".to_string(), "b.service".to_string(), "c.service".to_string()];
        let got = parse_states(&units, "active\ninactive\n");
        assert_eq!(got[0], ("a.service".into(), "active".into()));
        assert_eq!(got[1], ("b.service".into(), "inactive".into()));
        assert_eq!(got[2], ("c.service".into(), "unknown".into()));
    }

    #[test]
    fn shadow_run_never_performs() {
        // A live Kill would fail the exe re-check; in shadow it must not even try.
        assert!(ex().run("test", false, &Action::Kill { pid: 1, exe: "/sbin/init (deleted)".into() }));
    }

    #[test]
    fn kill_refuses_when_exe_changed() {
        let me = std::process::id();
        assert!(!ex().run("test", true, &Action::Kill { pid: me, exe: "/not/my/exe (deleted)".into() }));
    }

    #[test]
    fn freeze_refuses_pids_that_do_not_match() {
        let ex = Executor { freeze_pattern: Some("-m /definitely/not/a/model/dir/".into()), ..ex() };
        assert!(!ex.run("test", true, &Action::Freeze(std::process::id())));
        // No pattern configured: never signal anything.
        let ex = Executor { freeze_pattern: None, ..ex };
        assert!(!ex.run("test", true, &Action::Thaw(std::process::id())));
    }

    #[test]
    fn unconfigured_hooks_fail_instead_of_running_something() {
        let ex = Executor { wallpaper: None, ..ex() };
        assert!(!ex.run("test", true, &Action::WallpaperPause));
        assert!(!ex.run("test", true, &Action::ResumeHook));
    }

    #[test]
    fn describe_keeps_old_wording() {
        assert_eq!(describe(&Action::Stop(Scope::User, "indexer.service".into())), "paused (user)   indexer.service");
        assert_eq!(describe(&Action::Stop(Scope::System, "llm.service".into())), "stopped (system) llm.service");
    }

    #[test]
    fn http_status_line() {
        assert!(status_is_2xx("HTTP/1.1 200 OK\r\n"));
        assert!(status_is_2xx("HTTP/1.0 204 No Content"));
        assert!(!status_is_2xx("HTTP/1.1 503 Service Unavailable"));
        assert!(!status_is_2xx("SSH-2.0-OpenSSH"));
        assert!(!status_is_2xx(""));
        assert!(!http_ok("https://127.0.0.1/"), "non-http URLs are never probed");
    }

    #[test]
    fn http_probe_against_a_local_listener() {
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/health", l.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut req = [0u8; 256];
            let n = s.read(&mut req).unwrap();
            s.write_all(b"HTTP/1.0 200 OK\r\n\r\n").unwrap();
            String::from_utf8_lossy(&req[..n]).into_owned()
        });
        assert!(http_ok(&url));
        assert!(server.join().unwrap().starts_with("GET /health HTTP/1.0\r\nHost: 127.0.0.1\r\n"));
    }
}
