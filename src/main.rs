//! boxwatch: one small daemon for a Linux GPU workstation — a crash black box, a VRAM
//! guard and a game guard — replacing a set of polling shell/Python watchers.

mod blackbox;
mod cli;
mod config;
mod daemon;
mod detect;
mod exec;
mod gameguard;
mod gpu;
mod host;
mod procscan;
mod util;
mod vram;

use std::path::PathBuf;

/// Pull `--config PATH` / `--config=PATH` out of the arguments; the rest are positional.
fn split_args(raw: impl IntoIterator<Item = String>) -> Result<(Option<PathBuf>, Vec<String>), String> {
    let mut cfg = None;
    let mut rest = Vec::new();
    let mut it = raw.into_iter();
    while let Some(a) = it.next() {
        if a == "--config" {
            cfg = Some(PathBuf::from(it.next().ok_or("--config needs a path")?));
        } else if let Some(p) = a.strip_prefix("--config=") {
            cfg = Some(PathBuf::from(p));
        } else {
            rest.push(a);
        }
    }
    Ok((cfg, rest))
}

fn main() {
    util::init_time();
    let (cfg_path, args) = match split_args(std::env::args().skip(1)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("boxwatch: {e}\n{}", cli::USAGE);
            std::process::exit(2);
        }
    };
    let a1 = args.first().map(String::as_str).unwrap_or("status");
    let a2 = args.get(1).map(String::as_str);
    match a1 {
        "-V" | "--version" => {
            println!("boxwatch {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        "-h" | "--help" | "help" => {
            println!("{}", cli::USAGE);
            std::process::exit(0);
        }
        _ => {}
    }
    let (cfg, source) = match config::Config::load(cfg_path, &config::Env::from_process()) {
        Ok(v) => v,
        Err(e) => {
            // Refuse to run on a config we could not read: silently falling back to defaults
            // would quietly turn guards off.
            eprintln!("boxwatch: {e}");
            std::process::exit(2);
        }
    };
    if a1 != "watch" {
        // One-shot commands behave like other Unix tools when piped into `head`: exit quietly
        // on a closed pipe instead of panicking. The daemon keeps ignoring SIGPIPE.
        // SAFETY: called before any thread exists; SIG_DFL is always a valid disposition.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let code = match a1 {
        "watch" => daemon::run(&cfg),
        "status" => cli::status(&cfg),
        "game" => cli::game(&cfg, a2.unwrap_or("status")),
        "vram" => cli::vram(&cfg, a2.unwrap_or("status")),
        "config" => cli::show_config(&cfg, source.as_deref()),
        _ => {
            eprintln!("{}", cli::USAGE);
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn config_flag_anywhere() {
        assert_eq!(split_args(s(&["status"])).unwrap(), (None, s(&["status"])));
        assert_eq!(
            split_args(s(&["--config", "/c.toml", "game", "on"])).unwrap(),
            (Some("/c.toml".into()), s(&["game", "on"]))
        );
        assert_eq!(split_args(s(&["vram", "--config=/c.toml"])).unwrap(), (Some("/c.toml".into()), s(&["vram"])));
        assert!(split_args(s(&["status", "--config"])).is_err());
    }
}
