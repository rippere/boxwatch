//! `boxwatch watch`, the long-running daemon. Threads:
//!   gpu      NVML readings (a wedged GPU stalls only this thread)
//!   host     NVMe temperature, memory, load (hwmon reads can block in D state)
//!   journal  one long-lived `journalctl -f` for kernel warnings
//!   blackbox one fsynced line every few seconds
//!   guard    one /proc scan per tick -> game guard + VRAM guard decisions
//! Modules that are not live only log what they would do (shadow mode).

use std::fs;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::blackbox::{self, KBuf};
use crate::config::Config;
use crate::detect;
use crate::exec::{self, Action, Executor, Scope};
use crate::gameguard::{self, Guard, Mode, Step, World};
use crate::gpu::{self, GpuService};
use crate::host;
use crate::procscan::{self, Proc};
use crate::util;
use crate::vram::{self, Event, GpuProc, VramState};

const GPU_STALE_SECS: u64 = 15;
const HOST_STALE_SECS: u64 = 10;
/// Failed service starts after a game are retried every tick for about a minute.
const RESUME_RETRIES: u32 = 12;

/// One unit per non-blank line; ".service" is added to bare names.
pub fn parse_unit_list(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| if l.ends_with(".service") { l.to_string() } else { format!("{l}.service") })
        .collect()
}

/// The user units to pause: `user_units_command`'s output when it succeeds with at least
/// one name (re-run at every pause, so a unit added mid-flight still gets paused), else
/// the static `user_units` list.
pub fn load_user_units(cfg: &Config) -> Vec<String> {
    let g = &cfg.game;
    let from_cmd = match g.user_units_command.split_first() {
        Some((prog, args)) => {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match util::run_timeout(prog, &args, Duration::from_secs(10)) {
                Some(o) if o.status.success() => parse_unit_list(&String::from_utf8_lossy(&o.stdout)),
                _ => Vec::new(),
            }
        }
        None => Vec::new(),
    };
    if from_cmd.is_empty() {
        g.user_units.clone()
    } else {
        from_cmd
    }
}

pub fn run(cfg: &Config) -> i32 {
    util::install_signals();
    if let Err(e) = fs::create_dir_all(&cfg.state_dir) {
        util::log("box", &format!("cannot create {}: {e}", cfg.state_dir.display()));
    }
    util::set_decisions_path(cfg.state_dir.join("decisions.log"));
    // shadow-compare starts its window at the first of these lines.
    util::decide("box", cfg.live != Default::default(), &format!("started; live modules: {}", cfg.live.describe()));
    util::log("box", &format!("boxwatch {} up; live modules: {}", env!("CARGO_PKG_VERSION"), cfg.live.describe()));

    let cfg = Arc::new(cfg.clone());
    let gpu = Arc::new(GpuService::spawn(cfg.gpu_bus_id.clone()));
    let kbuf = blackbox::spawn_journal();
    // Host readings (NVMe hwmon can block in D state) on their own thread, like the GPU.
    let host_snap: util::Shared<String> = Arc::new(Mutex::new(None));
    {
        let s = host_snap.clone();
        thread::Builder::new()
            .name("host".into())
            .spawn(move || {
                while !util::stopping() {
                    util::put(&s, host::snapshot());
                    util::sleep_secs(2);
                }
            })
            .expect("spawn host thread");
    }
    {
        let (cfg, gpu) = (cfg.clone(), gpu.clone());
        thread::Builder::new()
            .name("blackbox".into())
            .spawn(move || blackbox_loop(&cfg, &gpu, &host_snap, &kbuf))
            .expect("spawn blackbox thread");
    }
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let guard = {
        let (cfg, gpu) = (cfg.clone(), gpu.clone());
        thread::Builder::new()
            .name("guard".into())
            .spawn(move || {
                guard_loop(&cfg, &gpu);
                let _ = done_tx.send(());
            })
            .expect("spawn guard thread")
    };

    while !util::stopping() {
        thread::sleep(Duration::from_millis(200));
    }
    util::log("box", "stop requested; finishing the current guard tick (max 10s)");
    if done_rx.recv_timeout(Duration::from_secs(10)).is_ok() {
        let _ = guard.join();
    } else {
        util::log("box", "guard tick still busy after 10s; thawing anyway");
    }
    // Never leave a process frozen. If a game is still up, the next start re-freezes it.
    if cfg.live.game {
        let ex = Executor::from_config(&cfg);
        for a in gameguard::thaw(&detect::freeze_targets(&procscan::scan(), ex.freeze_pattern.as_deref())) {
            ex.run("game", true, &a);
        }
    }
    util::log("box", "stopped");
    0
}

fn blackbox_loop(cfg: &Config, gpu: &GpuService, host_snap: &util::Shared<String>, kbuf: &KBuf) {
    let bb = &cfg.blackbox;
    let live = cfg.live.blackbox;
    util::log("box", &format!("black box {} -> {}", if live { "LIVE" } else { "shadow" }, bb.dir.display()));
    util::sleep_secs(2); // let the GPU worker take its first reading
    let mut mounted = true;
    let mut write_ok = true;
    while !util::stopping() {
        if bb.require_mount.as_deref().is_none_or(blackbox::is_mount) {
            if !mounted {
                util::log("box", "mount is back; black box resumed");
                mounted = true;
            }
            let st = util::stamp();
            let gpu_s = match gpu.fresh(Duration::from_secs(2)) {
                Ok(Ok(devs)) => gpu::format_devs(&devs),
                Ok(Err(e)) => format!("gpu=ERR({})", gpu::token(&e)),
                Err(stall) => stall,
            };
            let host_s = match util::get(host_snap) {
                Some((age, h)) if age <= HOST_STALE_SECS => h,
                Some((age, _)) => format!("host=STALL(last={age}s)"),
                None => "host=PENDING".into(),
            };
            let mut lines = vec![blackbox::compose(&st.time, &gpu_s, &host_s)];
            lines.extend(blackbox::drain(kbuf));
            let res = blackbox::append_fsync(&bb.dir, &st.date, &lines);
            if res.is_err() {
                blackbox::requeue(kbuf, lines.split_off(1));
            }
            match res {
                Ok(()) if !write_ok => {
                    util::log("box", "black box writes recovered");
                    write_ok = true;
                }
                Ok(()) => {}
                Err(e) if write_ok => {
                    util::log("box", &format!("black box write failed: {e}"));
                    write_ok = false;
                }
                Err(_) => {}
            }
        } else if mounted {
            let m = bb.require_mount.as_deref().unwrap_or(std::path::Path::new("?"));
            util::log("box", &format!("{} not mounted; black box paused", m.display()));
            mounted = false;
        }
        util::sleep_secs(bb.interval);
    }
}

fn world(cfg: &Config, ex: &Executor, procs: &[Proc], user_units: &[String], query_states: bool) -> World {
    let g = &cfg.game;
    let states = |scope: Scope, units: &[String]| -> Vec<(String, bool)> {
        if query_states {
            exec::active_states(scope, units)
        } else {
            units.iter().map(|u| (u.clone(), false)).collect()
        }
    };
    World {
        wallpaper_cmd: g.wallpaper.command.as_deref().is_some_and(util::is_executable),
        wallpaper_paused_marker: g.wallpaper.paused_marker.as_deref().is_some_and(|p| p.exists()),
        wallpaper_running: detect::comm_running(procs, &g.wallpaper.process),
        frozen: detect::freeze_targets(procs, ex.freeze_pattern.as_deref()),
        resume_hook: g.freeze.resume_command.as_deref().is_some_and(util::is_executable),
        user_units: states(Scope::User, user_units),
        system_units: states(Scope::System, &g.system_units),
    }
}

fn guard_loop(cfg: &Config, gpu: &GpuService) {
    let ex = Executor::from_config(cfg);
    let mut guard = Guard::default();
    let mut vstate = VramState::default();
    let mut next_vram = 0u64;
    let mut gpu_missing_logged = false;
    let mut user_units = load_user_units(cfg);
    let (g, v) = (&cfg.game, &cfg.vram);
    let (glive, vlive) = (cfg.live.game, cfg.live.vram);
    let want_bus = cfg.gpu_bus_id.as_deref();
    util::log(
        "game",
        &format!("guard up (poll={}s grace={}s) {}", g.poll, g.grace, if glive { "LIVE" } else { "shadow" }),
    );
    util::log(
        "vram",
        &format!(
            "guard up (gpu {}, warn={} crit={}) {}",
            gpu::describe_target(want_bus),
            v.warn_mib,
            v.crit_mib,
            if vlive { "LIVE" } else { "shadow" }
        ),
    );

    // Live only: marks "services are paused by us". A crash or restart mid-pause leaves it
    // behind, and the next run resumes normally once no game is running.
    let marker = cfg.state_dir.join("game-paused");
    if glive && marker.exists() {
        guard.gaming = true;
        util::decide("game", true, "found a pause left by a previous run; resuming once no game is running");
    }
    let mut pending: Vec<(Action, u32)> = Vec::new();
    let mut shadow_done: Vec<Action> = Vec::new();

    while !util::stopping() {
        let now = util::mono_secs();
        let procs = procscan::scan();
        let game = detect::game_running(&procs, &g.detect, g.gamemode);
        let mode = Mode::parse(&fs::read_to_string(&g.mode_file).unwrap_or_default());

        match guard.tick(mode, game, now, g.grace) {
            Step::Enforce { include_system, entering } => {
                if entering {
                    util::decide("game", glive, &format!("pause requested (mode={}) -> freeing GPU", mode.name()));
                    user_units = load_user_units(cfg);
                    if glive {
                        let _ = fs::write(&marker, b"");
                    }
                }
                pending.clear();
                if entering {
                    shadow_done.clear();
                }
                for a in gameguard::plan_enforce(include_system, &world(cfg, &ex, &procs, &user_units, true)) {
                    // Shadow never changes the world, so the same plan comes back every tick.
                    // Log it once per session (live re-plans only what something else restarted).
                    if glive || first_time(&mut shadow_done, &a) {
                        ex.run("game", glive, &a);
                    }
                }
            }
            Step::Resume { reason } => {
                shadow_done.clear();
                util::decide("game", glive, &format!("resuming services ({reason})"));
                for a in gameguard::plan_resume(&world(cfg, &ex, &procs, &user_units, false)) {
                    let ok = ex.run("game", glive, &a);
                    if !ok && matches!(a, Action::Start(..)) {
                        pending.push((a, 0));
                    }
                }
                util::decide("game", glive, "GAMING MODE OFF");
            }
            Step::Idle => retry_pending(&ex, glive, &mut pending),
        }
        if glive && !guard.gaming && pending.is_empty() && marker.exists() {
            let _ = fs::remove_file(&marker);
        }

        // Check often during a game, rarely otherwise.
        if now >= next_vram {
            let mut interval = if game { v.poll_game } else { v.poll_idle };
            let gaming_gpu = match gpu.cached() {
                Some((age, Ok(devs))) if age <= GPU_STALE_SECS => gpu::pick(devs, want_bus),
                _ => None,
            };
            match gaming_gpu {
                Some(d) => match (d.mem_free_mib, d.mem_used_mib) {
                    (Some(free), Some(used)) => {
                        gpu_missing_logged = false;
                        if let Some(ev) = vstate.observe(free, used, v.warn_mib, v.crit_mib) {
                            on_vram_event(cfg, &ex, ev, &d.procs);
                        }
                    }
                    _ => interval = v.poll_idle,
                },
                // First reading not in yet (startup): check again next tick, quietly.
                None if gpu.cached().is_none() => interval = 0,
                None => {
                    if !gpu_missing_logged {
                        util::log("vram", &format!("no fresh reading for GPU {}", gpu::describe_target(want_bus)));
                        gpu_missing_logged = true;
                    }
                    interval = v.poll_idle;
                }
            }
            next_vram = now + interval;
        }

        util::sleep_secs(g.poll);
    }
}

/// True the first time `a` is seen this session (and records it).
fn first_time(done: &mut Vec<Action>, a: &Action) -> bool {
    if done.contains(a) {
        return false;
    }
    done.push(a.clone());
    true
}

fn retry_pending(ex: &Executor, live: bool, pending: &mut Vec<(Action, u32)>) {
    pending.retain_mut(|(a, tries)| {
        if ex.run("game", live, a) {
            return false;
        }
        *tries += 1;
        if *tries >= RESUME_RETRIES {
            util::decide("game", live, &format!("giving up after {RESUME_RETRIES} retries: {}", exec::describe(a)));
            return false;
        }
        true
    });
}

fn on_vram_event(cfg: &Config, ex: &Executor, ev: Event, clients: &[GpuProc]) {
    let live = cfg.live.vram;
    match ev {
        Event::Crit { free, used, peak } => {
            util::decide("vram", live, &format!("CRIT free={free}MiB used={used}MiB peak={peak}MiB"));
            ex.run(
                "vram",
                live,
                &Action::Notify {
                    urgency: "critical",
                    title: format!("GPU memory critical — {free} MiB left"),
                    body: format!(
                        "{}Close something or the GPU may hang.",
                        vram::top_offenders(clients, 4, procscan::comm)
                    ),
                },
            );
            if cfg.vram.auto_reap {
                reap(cfg, ex, live, clients);
            }
        }
        Event::Warn { free, used } => {
            util::decide("vram", live, &format!("WARN free={free}MiB used={used}MiB"));
            ex.run(
                "vram",
                live,
                &Action::Notify {
                    urgency: "normal",
                    title: format!("GPU memory getting tight — {free} MiB left"),
                    body: vram::top_offenders(clients, 3, procscan::comm),
                },
            );
        }
        Event::Recovered { free } => util::decide("vram", live, &format!("RECOVERED free={free}MiB")),
    }
}

fn reap(cfg: &Config, ex: &Executor, live: bool, clients: &[GpuProc]) {
    let v = &cfg.vram;
    for o in vram::find_orphans(clients, v.orphan_min_mib, &v.protected, procscan::exe, procscan::comm) {
        let name = if o.comm.is_empty() { "process".to_string() } else { o.comm.clone() };
        util::decide("vram", live, &format!("ORPHAN pid={} comm={} vram={}MiB exe={}", o.pid, name, o.mib, o.exe));
        if ex.run("vram", live, &Action::Kill { pid: o.pid, exe: o.exe.clone() }) {
            ex.run(
                "vram",
                live,
                &Action::Notify {
                    urgency: "normal",
                    title: "Reclaimed GPU memory".into(),
                    body: format!("Stale {name} held {} MiB with a deleted binary.", o.mib),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Scope;

    #[test]
    fn shadow_logs_each_action_once_per_session() {
        let mut done = Vec::new();
        let stop = Action::Stop(Scope::User, "indexer.service".into());
        assert!(first_time(&mut done, &stop));
        assert!(!first_time(&mut done, &stop));
        assert!(first_time(&mut done, &Action::Stop(Scope::System, "llm.service".into())));
        done.clear(); // new session
        assert!(first_time(&mut done, &stop));
    }

    #[test]
    fn unit_lists_get_a_service_suffix_once() {
        assert_eq!(
            parse_unit_list("indexer\n\n  indexer@b \nother.service\n"),
            vec!["indexer.service".to_string(), "indexer@b.service".into(), "other.service".into()]
        );
        assert!(parse_unit_list("").is_empty());
    }

    #[test]
    fn user_units_fall_back_to_the_static_list() {
        let mut cfg = Config::defaults(&crate::config::Env { home: "/h".into(), ..Default::default() });
        cfg.game.user_units = vec!["a.service".into()];
        assert_eq!(load_user_units(&cfg), vec!["a.service".to_string()]);
        cfg.game.user_units_command = vec!["/nonexistent/units-cmd".into()];
        assert_eq!(load_user_units(&cfg), vec!["a.service".to_string()], "a failing command falls back");
        cfg.game.user_units_command = vec!["printf".into(), "x\\ny\\n".into()];
        assert_eq!(load_user_units(&cfg), vec!["x.service".to_string(), "y.service".into()]);
    }
}
