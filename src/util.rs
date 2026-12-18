//! Shared helpers: stop flag, local time stamps, logging, timed subprocesses, snapshots.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn install_signals() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}

pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Sleep up to `secs`, waking within 200 ms if a stop signal arrives.
pub fn sleep_secs(secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !stopping() {
        let now = Instant::now();
        if now >= end {
            break;
        }
        thread::sleep((end - now).min(Duration::from_millis(200)));
    }
}

static START: OnceLock<Instant> = OnceLock::new();

/// Seconds on a monotonic clock (never 0): immune to NTP steps and suspend/resume.
pub fn mono_secs() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_secs() + 1
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

extern "C" {
    fn tzset();
}

pub fn init_time() {
    // SAFETY: called once from main before any thread exists.
    unsafe { tzset() }
}

pub struct Stamp {
    pub date: String,
    pub time: String,
}

pub fn stamp() -> Stamp {
    let t = now_secs() as libc::time_t;
    // SAFETY: localtime_r writes only into the tm we own.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    Stamp {
        date: format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday),
        time: format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec),
    }
}

/// One line to stdout (journald adds the timestamp). Write errors are ignored, never panic.
pub fn log(module: &str, msg: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "[{module}] {msg}");
}

static DECISIONS: OnceLock<PathBuf> = OnceLock::new();
static DECISIONS_LOCK: Mutex<()> = Mutex::new(());
const DECISIONS_MAX: u64 = 2_000_000;

pub fn set_decisions_path(p: PathBuf) {
    let _ = DECISIONS.set(p);
}

/// A decision or observation, tagged live/SHADOW, to the journal and to decisions.log
/// (the file `scripts/shadow-compare` reads).
pub fn decide(module: &str, live: bool, msg: &str) {
    let tag = if live { "live" } else { "SHADOW" };
    log(module, &format!("{tag} {msg}"));
    let Some(p) = DECISIONS.get() else { return };
    let _g = DECISIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if fs::metadata(p).map(|m| m.len() > DECISIONS_MAX).unwrap_or(false) {
        let _ = fs::rename(p, p.with_extension("log.1"));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let st = stamp();
        let _ = writeln!(f, "{} {} [{module}] {tag} {msg}", st.date, st.time);
    }
}

/// Run a command, killing it if it outlives `timeout`. None on spawn failure or timeout.
pub fn run_timeout(prog: &str, args: &[&str], timeout: Duration) -> Option<Output> {
    let mut child =
        Command::new(prog).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            // A stop request aborts in-flight commands so shutdown can still thaw frozen processes.
            Ok(None) if start.elapsed() >= timeout || stopping() => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    }
}

pub fn run_ok(prog: &str, args: &[&str], timeout: Duration) -> bool {
    run_timeout(prog, args, timeout).map(|o| o.status.success()).unwrap_or(false)
}

pub fn is_executable(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// Latest value from a worker thread, with when it was taken.
pub type Shared<T> = Arc<Mutex<Option<(Instant, T)>>>;

pub fn put<T>(s: &Shared<T>, v: T) {
    *s.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), v));
}

/// (age in seconds, value)
pub fn get<T: Clone>(s: &Shared<T>) -> Option<(u64, T)> {
    s.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|(t, v)| (t.elapsed().as_secs(), v.clone()))
}
