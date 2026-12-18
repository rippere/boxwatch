//! The crash black box: one fsynced line every few seconds, ideally on a different disk
//! from root, so a hard hang or a crash that takes out the root NVMe still leaves a record
//! of the last seconds before it: GPU power/temperature/utilisation, NVMe temperatures,
//! memory, load, and any kernel warnings.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::util;

pub const KBUF_CAP: usize = 5000;
pub type KBuf = Arc<Mutex<VecDeque<String>>>;

pub fn compose(time: &str, gpu: &str, host: &str) -> String {
    format!("{time} {gpu} {host}")
}

/// A journalctl output line as a black-box line, dropping blanks and `-- ... --` markers.
pub fn kernel_line(raw: &str) -> Option<String> {
    let l = raw.trim_end_matches(['\r', '\n']);
    if l.is_empty() || l.starts_with("--") {
        None
    } else {
        Some(format!("  K {l}"))
    }
}

/// Same test as Python's os.path.ismount: never write into the bare mountpoint on root.
pub fn is_mount(p: &Path) -> bool {
    match (fs::metadata(p), fs::metadata(p.join(".."))) {
        (Ok(a), Ok(b)) => a.dev() != b.dev() || a.ino() == b.ino(),
        _ => false,
    }
}

pub fn append_fsync(dir: &Path, date: &str, lines: &[String]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut f = OpenOptions::new().create(true).append(true).open(dir.join(format!("{date}.log")))?;
    let mut buf = lines.join("\n");
    buf.push('\n');
    f.write_all(buf.as_bytes())?;
    f.sync_all()
}

/// Kernel warnings from ONE long-lived `journalctl -f`, instead of a new process every tick.
/// Like the old script, only warnings logged while boxwatch runs are recorded.
pub fn spawn_journal() -> KBuf {
    let buf: KBuf = Arc::new(Mutex::new(VecDeque::new()));
    let out = buf.clone();
    thread::Builder::new()
        .name("journal".into())
        .spawn(move || {
            while !util::stopping() {
                let mut cmd = Command::new("journalctl");
                cmd.args(["-b", "-k", "-p", "warning", "--no-pager", "-o", "short-precise", "-f", "-n", "0"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                // SAFETY: prctl is async-signal-safe; makes journalctl die with us.
                unsafe {
                    cmd.pre_exec(|| {
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong);
                        Ok(())
                    });
                }
                match cmd.spawn() {
                    Ok(mut child) => {
                        if let Some(stdout) = child.stdout.take() {
                            let mut r = BufReader::new(stdout);
                            let mut raw = Vec::new();
                            loop {
                                raw.clear();
                                match r.read_until(b'\n', &mut raw) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        if let Some(l) = kernel_line(&String::from_utf8_lossy(&raw)) {
                                            let mut q = out.lock().unwrap_or_else(|e| e.into_inner());
                                            if q.len() >= KBUF_CAP {
                                                q.pop_front();
                                            }
                                            q.push_back(l);
                                        }
                                    }
                                }
                            }
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        if !util::stopping() {
                            util::log("box", "journalctl follower exited; restarting in 10s");
                        }
                    }
                    Err(e) => util::log("box", &format!("cannot start journalctl: {e}; retrying in 10s")),
                }
                util::sleep_secs(10);
            }
        })
        .expect("spawn journal thread");
    buf
}

/// Put kernel lines back (in order) after a failed write, so they go out with the next one.
pub fn requeue(buf: &KBuf, lines: Vec<String>) {
    let mut q = buf.lock().unwrap_or_else(|e| e.into_inner());
    for l in lines.into_iter().rev() {
        if q.len() >= KBUF_CAP {
            break;
        }
        q.push_front(l);
    }
}

pub fn drain(buf: &KBuf) -> Vec<String> {
    buf.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_lines_filtered_and_indented() {
        assert_eq!(kernel_line("-- No entries --\n"), None);
        assert_eq!(kernel_line("\n"), None);
        assert_eq!(
            kernel_line("Nov 22 14:55:06.123456 myhost kernel: NVRM: Xid 109\n"),
            Some("  K Nov 22 14:55:06.123456 myhost kernel: NVRM: Xid 109".into())
        );
    }

    #[test]
    fn compose_matches_crash_blackbox_order() {
        assert_eq!(
            compose("14:55:06", "gpu0=1.00W/40C/0%", "nvme0=41C memavail=1M swapused=0M load=0.5"),
            "14:55:06 gpu0=1.00W/40C/0% nvme0=41C memavail=1M swapused=0M load=0.5"
        );
    }

    #[test]
    fn root_is_a_mount_and_a_plain_dir_is_not() {
        assert!(is_mount(Path::new("/")));
        assert!(!is_mount(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").as_path()));
    }

    #[test]
    fn append_writes_lines() {
        let dir = std::env::temp_dir().join(format!("boxwatch-test-{}", std::process::id()));
        append_fsync(&dir, "2026-01-01", &["a".into(), "  K b".into()]).unwrap();
        append_fsync(&dir, "2026-01-01", &["c".into()]).unwrap();
        let got = fs::read_to_string(dir.join("2026-01-01.log")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, "a\n  K b\nc\n");
    }
}
