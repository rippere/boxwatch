//! One-shot commands: `status`, `game <mode>`, `vram ...`. They act immediately; shadow
//! mode applies only to the daemon.

use std::fs;
use std::io::Write;

use crate::config::Config;
use crate::exec::{self, Action, Executor, Scope};
use crate::gameguard::Mode;
use crate::{daemon, detect, gpu, procscan, vram};

pub const USAGE: &str = "\
usage: boxwatch [--config PATH] COMMAND

commands:
  watch                                    run the daemon (what the systemd unit runs)
  status                                   mode, game detected, GPUs, paused units
  game on|off|hybrid|auto|toggle|status    set the game guard mode
  vram status|reap|kill-orphans            watched GPU's memory and clients; list or kill orphans
  config                                   print where the config came from and what it resolved to

config: --config PATH, else $BOXWATCH_CONFIG, else $XDG_CONFIG_HOME/boxwatch/config.toml";

fn read_mode(cfg: &Config) -> Mode {
    Mode::parse(&fs::read_to_string(&cfg.game.mode_file).unwrap_or_default())
}

fn opt(v: Option<u64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "?".into())
}

fn short(u: &str) -> String {
    format!("{}:", u.trim_end_matches(".service"))
}

pub fn status(cfg: &Config) -> i32 {
    let g = &cfg.game;
    let want_bus = cfg.gpu_bus_id.as_deref();
    let procs = procscan::scan();
    println!("mode:           {}", read_mode(cfg).name());
    println!("game detected:  {}", if detect::game_running(&procs, &g.detect, g.gamemode) { "yes" } else { "no" });
    let mut reader = gpu::GpuReader::new();
    match reader.sample(want_bus) {
        Ok(devs) => {
            for d in &devs {
                let tag = if gpu::is_target(d.index, &d.bus_id, want_bus) { "  <- watched" } else { "" };
                println!(
                    "{:<15} {} used {} MiB, free {} MiB{tag}",
                    format!("gpu{}:", d.index),
                    d.bus_id,
                    opt(d.mem_used_mib),
                    opt(d.mem_free_mib)
                );
            }
        }
        Err(e) => println!("gpu:            ERR {e}"),
    }
    for (u, s) in exec::unit_states(Scope::System, &g.system_units) {
        println!("{:<15} {s}", short(&u));
    }
    for (u, s) in exec::unit_states(Scope::User, &daemon::load_user_units(cfg)) {
        println!("{:<15} {s}", short(&u));
    }
    if g.freeze.cmdline_contains.is_some() {
        let frozen = detect::freeze_targets(&procs, g.freeze.cmdline_contains.as_deref());
        let line = match frozen.first() {
            None => "none running".to_string(),
            Some((pid, 'T')) => format!("frozen (pid {pid})"),
            Some((pid, _)) => format!("running (pid {pid})"),
        };
        println!("freezable:      {line}");
    }
    let svc = exec::unit_states(Scope::User, &["boxwatch.service".to_string()]);
    println!("boxwatch:       {}", svc.first().map(|(_, s)| s.as_str()).unwrap_or("unknown"));
    0
}

pub fn game(cfg: &Config, sub: &str) -> i32 {
    let (mode, msg) = match sub {
        "on" => ("on", "ON     — pausing everything configured now, game or not."),
        "off" => ("off", "OFF    — never pausing anything."),
        "hybrid" => ("hybrid", "HYBRID — pausing user units during games; system units stay up."),
        "auto" => ("auto", "AUTO   — pausing while a game is detected."),
        "toggle" if read_mode(cfg) == Mode::On => ("auto", "AUTO"),
        "toggle" => ("on", "ON"),
        "status" => return status(cfg),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    let mode_file = &cfg.game.mode_file;
    if let Some(dir) = mode_file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Err(e) = fs::write(mode_file, format!("{mode}\n")) {
        eprintln!("cannot write {}: {e}", mode_file.display());
        return 1;
    }
    println!("game guard: {msg}");
    println!("(applies within one poll; run 'boxwatch status' to confirm)");
    0
}

pub fn vram(cfg: &Config, sub: &str) -> i32 {
    if !matches!(sub, "status" | "reap" | "kill-orphans") {
        eprintln!("{USAGE}");
        return 2;
    }
    let want_bus = cfg.gpu_bus_id.as_deref();
    let mut reader = gpu::GpuReader::new();
    let devs = match reader.sample(want_bus) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("gpu: {e}");
            return 1;
        }
    };
    let Some(d) = gpu::pick(devs, want_bus) else {
        eprintln!("watched GPU ({}) not found", gpu::describe_target(want_bus));
        return 1;
    };
    let v = &cfg.vram;
    if sub == "status" {
        println!("GPU index {}  ({})", d.index, d.bus_id);
        println!("used: {} MiB   free: {} MiB", opt(d.mem_used_mib), opt(d.mem_free_mib));
        println!("thresholds: warn <{} MiB, crit <{} MiB", v.warn_mib, v.crit_mib);
        println!("\nclients:");
        for p in &d.procs {
            println!("  {:<8} {:<7} MiB  {}", p.pid, p.mib, procscan::comm(p.pid).unwrap_or_else(|| "?".into()));
        }
        return 0;
    }
    let orphans = vram::find_orphans(&d.procs, v.orphan_min_mib, &v.protected, procscan::exe, procscan::comm);
    if orphans.is_empty() {
        println!("no orphaned GPU clients");
        return 0;
    }
    let ex = Executor::from_config(cfg);
    for o in &orphans {
        println!("orphan pid={} comm={} vram={}MiB exe={}", o.pid, o.comm, o.mib, o.exe);
        if sub == "kill-orphans" {
            ex.run("vram", true, &Action::Kill { pid: o.pid, exe: o.exe.clone() });
        }
    }
    0
}

pub fn show_config(cfg: &Config, source: Option<&std::path::Path>) -> i32 {
    let head = match source {
        Some(p) => format!("# from {}", p.display()),
        None => "# no config file found; built-in defaults".into(),
    };
    // Ignore write errors (e.g. piped into `head`) instead of panicking on a closed pipe.
    let _ = writeln!(std::io::stdout(), "{head}\n{cfg:#?}");
    0
}
