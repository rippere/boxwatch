//! Runtime configuration: built-in defaults, then a TOML file, then `BOXWATCH_LIVE`.
//!
//! The file is looked up in this order: `--config PATH`, `$BOXWATCH_CONFIG`,
//! `$XDG_CONFIG_HOME/boxwatch/config.toml` (or `~/.config/boxwatch/config.toml`).
//! A file named explicitly must exist; the default location may be absent, and then the
//! built-in defaults apply. Unknown keys are an error, so a typo never silently falls back.
//! `config.example.toml` documents every key.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Which modules act for real. Anything not listed only logs what it would do (shadow).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Live {
    pub blackbox: bool,
    pub vram: bool,
    pub game: bool,
}

impl Live {
    /// Module names to flags. Returns the names it did not recognise alongside.
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> (Live, Vec<String>) {
        let mut l = Live::default();
        let mut unknown = Vec::new();
        for part in names.into_iter().map(str::trim).filter(|p| !p.is_empty()) {
            match part {
                "all" => {
                    l.blackbox = true;
                    l.vram = true;
                    l.game = true;
                }
                "blackbox" => l.blackbox = true,
                "vram" => l.vram = true,
                "game" => l.game = true,
                other => unknown.push(other.to_string()),
            }
        }
        (l, unknown)
    }

    /// The comma-separated form used by `BOXWATCH_LIVE`. Unknown names are ignored with a warning.
    pub fn parse(s: &str) -> Live {
        let (l, unknown) = Live::from_names(s.split(','));
        for u in unknown {
            eprintln!("[box] ignoring unknown BOXWATCH_LIVE module {u:?}");
        }
        l
    }

    pub fn describe(&self) -> String {
        let mut v = Vec::new();
        if self.blackbox {
            v.push("blackbox");
        }
        if self.vram {
            v.push("vram");
        }
        if self.game {
            v.push("game");
        }
        if v.is_empty() {
            "none (all shadow)".into()
        } else {
            v.join(",")
        }
    }
}

/// A process that counts as "a game is running". All given parts must hold:
/// argv[0]'s basename is one of `programs` (if any are listed), and, after the first
/// occurrence of `after` in the command line (or anywhere if `after` is empty), one of
/// `any` appears (if any are listed). A rule with neither `programs` nor `any` never matches.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct GameRule {
    pub name: String,
    pub programs: Vec<String>,
    pub after: String,
    pub any: Vec<String>,
}

pub fn default_game_rules() -> Vec<GameRule> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    vec![
        // Every native and Proton Steam title runs under `reaper SteamLaunch AppId=N`.
        GameRule {
            name: "steam".into(),
            programs: s(&["reaper"]),
            after: "reaper".into(),
            any: s(&["SteamLaunch AppId="]),
        },
        // Minecraft client JVM: Prism/MultiMC entry points or the vanilla client main class.
        GameRule {
            name: "minecraft".into(),
            programs: s(&["java", "javaw"]),
            after: "java".into(),
            any: s(&["org.prismlauncher.EntryPoint", "org.multimc.EntryPoint", "net.minecraft.client.main.Main"]),
        },
    ]
}

/// Display servers and session daemons: never reaped, whatever they hold.
pub const DEFAULT_PROTECTED: [&str; 9] =
    ["Hyprland", "Xorg", "Xwayland", "gnome-shell", "kwin_wayland", "sway", "systemd", "gdm", "sddm"];

// ---- the file, as written ---------------------------------------------------------------
// Paths are strings here: "" means "use the default" (or "feature off", where noted), and a
// leading "~/" is the home directory.

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileCfg {
    live: Vec<String>,
    state_dir: String,
    gpu: GpuFile,
    blackbox: BlackboxFile,
    vram: VramFile,
    game: GameFile,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GpuFile {
    bus_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BlackboxFile {
    dir: String,
    shadow_dir: String,
    require_mount: String,
    interval_secs: u64,
}

impl Default for BlackboxFile {
    fn default() -> Self {
        BlackboxFile { dir: String::new(), shadow_dir: String::new(), require_mount: String::new(), interval_secs: 5 }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct VramFile {
    warn_mib: u64,
    crit_mib: u64,
    poll_idle_secs: u64,
    poll_game_secs: u64,
    auto_reap: bool,
    orphan_min_mib: u64,
    protected: Vec<String>,
}

impl Default for VramFile {
    fn default() -> Self {
        VramFile {
            warn_mib: 1200,
            crit_mib: 600,
            poll_idle_secs: 30,
            poll_game_secs: 5,
            auto_reap: true,
            orphan_min_mib: 100,
            protected: DEFAULT_PROTECTED.iter().map(|s| s.to_string()).collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GameFile {
    poll_secs: u64,
    grace_secs: u64,
    mode_file: String,
    gamemode: bool,
    detect: Vec<GameRule>,
    user_units: Vec<String>,
    user_units_command: Vec<String>,
    system_units: Vec<String>,
    wallpaper: WallpaperFile,
    freeze: FreezeFile,
}

impl Default for GameFile {
    fn default() -> Self {
        GameFile {
            poll_secs: 5,
            grace_secs: 15,
            mode_file: String::new(),
            gamemode: true,
            detect: default_game_rules(),
            user_units: Vec::new(),
            user_units_command: Vec::new(),
            system_units: Vec::new(),
            wallpaper: WallpaperFile::default(),
            freeze: FreezeFile::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WallpaperFile {
    command: String,
    process: String,
    paused_marker: String,
}

impl Default for WallpaperFile {
    fn default() -> Self {
        WallpaperFile { command: String::new(), process: "mpvpaper".into(), paused_marker: String::new() }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FreezeFile {
    cmdline_contains: String,
    resume_command: String,
    resume_wait_url: String,
}

// ---- the resolved config the daemon uses ------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub live: Live,
    /// boxwatch's own state: decisions.log and the "services paused by us" marker.
    pub state_dir: PathBuf,
    /// PCI bus id of the GPU the VRAM guard watches; None = GPU index 0.
    pub gpu_bus_id: Option<String>,
    pub blackbox: Blackbox,
    pub vram: Vram,
    pub game: Game,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Blackbox {
    /// Where lines go right now: `dir` when the module is live, `shadow_dir` otherwise.
    pub dir: PathBuf,
    /// Write only while this is a mount point (e.g. a second disk). None = always write.
    pub require_mount: Option<PathBuf>,
    pub interval: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Vram {
    pub warn_mib: u64,
    pub crit_mib: u64,
    pub poll_idle: u64,
    pub poll_game: u64,
    pub auto_reap: bool,
    pub orphan_min_mib: u64,
    pub protected: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Game {
    pub poll: u64,
    pub grace: u64,
    pub mode_file: PathBuf,
    pub gamemode: bool,
    pub detect: Vec<GameRule>,
    /// User-scope units stopped while a game runs. Also the fallback when
    /// `user_units_command` fails or prints nothing.
    pub user_units: Vec<String>,
    /// argv of a command printing one unit name per line; re-run at every pause.
    pub user_units_command: Vec<String>,
    /// System-scope units stopped in auto/on mode and kept running in hybrid mode.
    pub system_units: Vec<String>,
    pub wallpaper: Wallpaper,
    pub freeze: Freeze,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Wallpaper {
    /// Executable run as `<command> pause` / `<command> resume`. None = feature off.
    pub command: Option<PathBuf>,
    /// Process name (comm) of the wallpaper player; pause only if it is running.
    pub process: String,
    /// File whose existence means "the wallpaper is paused"; resume only if present.
    pub paused_marker: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Freeze {
    /// SIGSTOP processes whose command line contains this during a game. None = off.
    pub cmdline_contains: Option<String>,
    /// Run once after a game (detached), e.g. to process work queued while paused.
    pub resume_command: Option<PathBuf>,
    /// Before `resume_command`, wait up to 3 minutes for this http:// URL to answer 2xx.
    pub resume_wait_url: Option<String>,
}

/// The bits of the process environment configuration depends on (injectable for tests).
#[derive(Clone, Debug, Default)]
pub struct Env {
    pub home: PathBuf,
    pub xdg_config: Option<PathBuf>,
    pub xdg_state: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub live: Option<String>,
}

fn var(k: &str) -> Option<String> {
    env::var(k).ok().filter(|v| !v.is_empty())
}

impl Env {
    pub fn from_process() -> Env {
        Env {
            home: var("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/root")),
            xdg_config: var("XDG_CONFIG_HOME").map(PathBuf::from),
            xdg_state: var("XDG_STATE_HOME").map(PathBuf::from),
            config: var("BOXWATCH_CONFIG").map(PathBuf::from),
            live: env::var("BOXWATCH_LIVE").ok(),
        }
    }

    fn state_home(&self) -> PathBuf {
        self.xdg_state.clone().unwrap_or_else(|| self.home.join(".local/state"))
    }

    pub fn default_config_path(&self) -> PathBuf {
        self.xdg_config.clone().unwrap_or_else(|| self.home.join(".config")).join("boxwatch/config.toml")
    }
}

/// "~" and "~/x" are the home directory; anything else is taken as written.
pub fn expand(p: &str, home: &Path) -> PathBuf {
    if p == "~" {
        home.to_path_buf()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(p)
    }
}

fn opt_path(p: &str, home: &Path) -> Option<PathBuf> {
    let p = p.trim();
    (!p.is_empty()).then(|| expand(p, home))
}

fn opt_str(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

impl Config {
    /// Built-in defaults only (what you get with no config file and no BOXWATCH_LIVE).
    #[cfg(test)]
    pub fn defaults(env: &Env) -> Config {
        Config::from_toml("", &Env { live: None, ..env.clone() }).expect("empty config is valid")
    }

    /// Parse a config file's text and resolve it against `env`.
    pub fn from_toml(text: &str, env: &Env) -> Result<Config, String> {
        let f: FileCfg = toml::from_str(text).map_err(|e| e.to_string())?;
        let home = env.home.as_path();
        let state_dir = opt_path(&f.state_dir, home).unwrap_or_else(|| env.state_home().join("boxwatch"));

        let (mut live, unknown) = Live::from_names(f.live.iter().map(String::as_str));
        if !unknown.is_empty() {
            return Err(format!("live: unknown module(s) {unknown:?} (expected blackbox, vram, game or all)"));
        }
        if let Some(l) = &env.live {
            live = Live::parse(l);
        }

        let bb_dir = opt_path(&f.blackbox.dir, home).unwrap_or_else(|| state_dir.join("blackbox"));
        // Shadow writes beside the real log so the two can be compared line for line.
        let bb_shadow = opt_path(&f.blackbox.shadow_dir, home).unwrap_or_else(|| bb_dir.join("boxwatch-shadow"));

        let v = f.vram;
        if v.crit_mib > v.warn_mib {
            return Err(format!("vram: crit_mib ({}) must not exceed warn_mib ({})", v.crit_mib, v.warn_mib));
        }
        let mut g = f.game;
        if let Some(prog) = g.user_units_command.first_mut() {
            if prog.trim().is_empty() {
                return Err("game.user_units_command: the program (first element) is empty".into());
            }
            *prog = expand(prog, home).to_string_lossy().into_owned();
        }
        let resume_wait_url = opt_str(&g.freeze.resume_wait_url);
        if let Some(u) = &resume_wait_url {
            if parse_http_url(u).is_none() {
                return Err(format!("game.freeze.resume_wait_url: {u:?} is not a plain http://host:port/path URL"));
            }
        }

        Ok(Config {
            gpu_bus_id: opt_str(&f.gpu.bus_id),
            blackbox: Blackbox {
                dir: if live.blackbox { bb_dir } else { bb_shadow },
                require_mount: opt_path(&f.blackbox.require_mount, home),
                interval: f.blackbox.interval_secs.max(1),
            },
            vram: Vram {
                warn_mib: v.warn_mib,
                crit_mib: v.crit_mib,
                poll_idle: v.poll_idle_secs,
                poll_game: v.poll_game_secs,
                auto_reap: v.auto_reap,
                orphan_min_mib: v.orphan_min_mib,
                protected: v.protected,
            },
            game: Game {
                poll: g.poll_secs.max(1),
                grace: g.grace_secs,
                mode_file: opt_path(&g.mode_file, home).unwrap_or_else(|| state_dir.join("mode")),
                gamemode: g.gamemode,
                detect: g.detect,
                user_units: g.user_units,
                user_units_command: g.user_units_command,
                system_units: g.system_units,
                wallpaper: Wallpaper {
                    command: opt_path(&g.wallpaper.command, home),
                    process: g.wallpaper.process,
                    paused_marker: opt_path(&g.wallpaper.paused_marker, home),
                },
                freeze: Freeze {
                    cmdline_contains: opt_str(&g.freeze.cmdline_contains),
                    resume_command: opt_path(&g.freeze.resume_command, home),
                    resume_wait_url,
                },
            },
            state_dir,
            live,
        })
    }

    /// Find, read and resolve the config. Returns the file used, if any.
    pub fn load(cli_path: Option<PathBuf>, env: &Env) -> Result<(Config, Option<PathBuf>), String> {
        let (path, required) = match cli_path.or_else(|| env.config.clone()) {
            Some(p) => (p, true),
            None => (env.default_config_path(), false),
        };
        match fs::read_to_string(&path) {
            Ok(text) => {
                let cfg = Config::from_toml(&text, env).map_err(|e| format!("{}: {e}", path.display()))?;
                Ok((cfg, Some(path)))
            }
            Err(e) if required || e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("cannot read config {}: {e}", path.display()))
            }
            Err(_) => Ok((Config::from_toml("", env)?, None)),
        }
    }
}

/// `http://host:port/path` -> ("host:port", "/path"). Port defaults to 80, path to "/".
/// Only plain HTTP: the probe is a liveness check against a local service.
pub fn parse_http_url(url: &str) -> Option<(String, String)> {
    let rest = url.trim().strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if hostport.is_empty() || hostport.contains('@') {
        return None;
    }
    let hostport = if hostport.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
        hostport.to_string()
    } else if hostport.contains(':') {
        return None;
    } else {
        format!("{hostport}:80")
    };
    Some((hostport, path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        Env { home: "/home/u".into(), ..Default::default() }
    }

    #[test]
    fn live_parses_lists_and_all() {
        assert_eq!(Live::parse(""), Live::default());
        let l = Live::parse(" blackbox , vram");
        assert!(l.blackbox && l.vram && !l.game);
        let a = Live::parse("all");
        assert!(a.blackbox && a.vram && a.game);
        assert_eq!(Live::parse("bogus"), Live::default());
        assert_eq!(Live::default().describe(), "none (all shadow)");
        assert_eq!(Live::from_names(["game", "nope"]).1, vec!["nope".to_string()]);
    }

    #[test]
    fn defaults_are_generic_and_under_xdg_state() {
        let c = Config::defaults(&env());
        assert_eq!(c.live, Live::default());
        assert_eq!(c.state_dir, PathBuf::from("/home/u/.local/state/boxwatch"));
        assert_eq!(c.game.mode_file, PathBuf::from("/home/u/.local/state/boxwatch/mode"));
        // Not live, so the black box writes to the shadow dir.
        assert_eq!(c.blackbox.dir, PathBuf::from("/home/u/.local/state/boxwatch/blackbox/boxwatch-shadow"));
        assert_eq!(c.blackbox.require_mount, None);
        assert_eq!(c.gpu_bus_id, None);
        assert_eq!((c.vram.warn_mib, c.vram.crit_mib, c.vram.orphan_min_mib), (1200, 600, 100));
        assert_eq!((c.game.poll, c.game.grace), (5, 15));
        assert!(c.game.user_units.is_empty() && c.game.system_units.is_empty());
        assert_eq!(c.game.detect, default_game_rules());
        assert_eq!(c.game.wallpaper.command, None);
        assert_eq!(c.game.freeze.cmdline_contains, None);
    }

    #[test]
    fn xdg_state_home_is_honoured() {
        let e = Env { xdg_state: Some("/var/st".into()), ..env() };
        assert_eq!(Config::defaults(&e).state_dir, PathBuf::from("/var/st/boxwatch"));
    }

    #[test]
    fn full_file_resolves() {
        let text = r#"
            live = ["blackbox", "vram"]
            state_dir = "~/st"
            [gpu]
            bus_id = "00000000:01:00.0"
            [blackbox]
            dir = "/data/blackbox"
            require_mount = "/data"
            interval_secs = 0
            [vram]
            warn_mib = 2000
            crit_mib = 1000
            protected = ["Xorg"]
            [game]
            mode_file = "~/mode"
            user_units = ["indexer.service"]
            user_units_command = ["~/bin/units", "list"]
            system_units = ["llm.service"]
            [[game.detect]]
            name = "doom"
            programs = ["gzdoom"]
            [game.wallpaper]
            command = "~/bin/wall"
            paused_marker = "~/.wall-paused"
            [game.freeze]
            cmdline_contains = "-m /models/"
            resume_command = "/usr/local/bin/catch-up"
            resume_wait_url = "http://127.0.0.1:8080/health"
        "#;
        let c = Config::from_toml(text, &env()).unwrap();
        assert!(c.live.blackbox && c.live.vram && !c.live.game);
        assert_eq!(c.state_dir, PathBuf::from("/home/u/st"));
        assert_eq!(c.gpu_bus_id.as_deref(), Some("00000000:01:00.0"));
        assert_eq!(c.blackbox.dir, PathBuf::from("/data/blackbox"));
        assert_eq!(c.blackbox.require_mount, Some(PathBuf::from("/data")));
        assert_eq!(c.blackbox.interval, 1, "interval is clamped to >= 1");
        assert_eq!((c.vram.warn_mib, c.vram.crit_mib), (2000, 1000));
        assert_eq!(c.vram.protected, vec!["Xorg".to_string()]);
        assert_eq!(c.game.mode_file, PathBuf::from("/home/u/mode"));
        assert_eq!(c.game.detect.len(), 1, "a [[game.detect]] list replaces the defaults");
        assert_eq!(c.game.user_units_command, vec!["/home/u/bin/units".to_string(), "list".to_string()]);
        assert_eq!(c.game.wallpaper.command, Some(PathBuf::from("/home/u/bin/wall")));
        assert_eq!(c.game.wallpaper.process, "mpvpaper");
        assert_eq!(c.game.freeze.resume_wait_url.as_deref(), Some("http://127.0.0.1:8080/health"));
    }

    #[test]
    fn env_live_overrides_the_file() {
        let e = Env { live: Some("game".into()), ..env() };
        let c = Config::from_toml(r#"live = ["all"]"#, &e).unwrap();
        assert!(c.live.game && !c.live.blackbox && !c.live.vram);
        // An empty BOXWATCH_LIVE (as in the shipped unit file) means "all shadow".
        let e = Env { live: Some(String::new()), ..env() };
        assert_eq!(Config::from_toml(r#"live = ["all"]"#, &e).unwrap().live, Live::default());
    }

    #[test]
    fn live_blackbox_writes_to_the_real_dir() {
        let c = Config::from_toml("live = [\"blackbox\"]\n[blackbox]\ndir = \"/bb\"", &env()).unwrap();
        assert_eq!(c.blackbox.dir, PathBuf::from("/bb"));
        let c = Config::from_toml("[blackbox]\ndir = \"/bb\"\nshadow_dir = \"/sh\"", &env()).unwrap();
        assert_eq!(c.blackbox.dir, PathBuf::from("/sh"));
    }

    #[test]
    fn mistakes_are_errors_not_silent_defaults() {
        assert!(Config::from_toml("warn_mib = 5", &env()).unwrap_err().contains("unknown field"));
        assert!(Config::from_toml("[vram]\nwarn_mb = 5", &env()).is_err());
        assert!(Config::from_toml("live = [\"gpu\"]", &env()).unwrap_err().contains("unknown module"));
        assert!(Config::from_toml("[vram]\nwarn_mib = 100\ncrit_mib = 200", &env()).is_err());
        assert!(Config::from_toml("[game.freeze]\nresume_wait_url = \"https://x\"", &env()).is_err());
        assert!(Config::from_toml("[game]\nuser_units_command = [\"\"]", &env()).is_err());
        assert!(Config::from_toml("[vram]\nwarn_mib = \"lots\"", &env()).is_err());
    }

    #[test]
    fn load_requires_explicit_files_but_not_the_default() {
        let dir = std::env::temp_dir().join(format!("boxwatch-cfg-{}", std::process::id()));
        let e = Env { xdg_config: Some(dir.clone()), ..env() };
        let (c, used) = Config::load(None, &e).unwrap();
        assert_eq!((c, used), (Config::defaults(&e), None));
        assert!(Config::load(Some(dir.join("missing.toml")), &e).is_err());
        let e2 = Env { config: Some(dir.join("missing.toml")), ..e.clone() };
        assert!(Config::load(None, &e2).is_err(), "BOXWATCH_CONFIG must exist too");

        fs::create_dir_all(dir.join("boxwatch")).unwrap();
        fs::write(dir.join("boxwatch/config.toml"), "[vram]\nwarn_mib = 3000\n").unwrap();
        let (c, used) = Config::load(None, &e).unwrap();
        assert_eq!(c.vram.warn_mib, 3000);
        assert_eq!(used, Some(dir.join("boxwatch/config.toml")));
        fs::write(dir.join("boxwatch/config.toml"), "[vram\n").unwrap();
        let err = Config::load(None, &e).unwrap_err();
        fs::remove_dir_all(&dir).unwrap();
        assert!(err.contains("config.toml"), "{err}");
    }

    #[test]
    fn example_config_parses_and_matches_the_defaults() {
        let text = include_str!("../config.example.toml");
        assert_eq!(Config::from_toml(text, &env()).unwrap(), Config::defaults(&env()));
    }

    #[test]
    fn tilde_expansion() {
        let h = Path::new("/h");
        assert_eq!(expand("~", h), PathBuf::from("/h"));
        assert_eq!(expand("~/a/b", h), PathBuf::from("/h/a/b"));
        assert_eq!(expand("/abs", h), PathBuf::from("/abs"));
        assert_eq!(expand("~other/x", h), PathBuf::from("~other/x"));
    }

    #[test]
    fn http_urls() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:11434/api/version"),
            Some(("127.0.0.1:11434".into(), "/api/version".into()))
        );
        assert_eq!(parse_http_url("http://localhost"), Some(("localhost:80".into(), "/".into())));
        assert_eq!(parse_http_url("https://localhost/"), None);
        assert_eq!(parse_http_url("http://host:notaport/"), None);
        assert_eq!(parse_http_url("http://user@host/"), None);
        assert_eq!(parse_http_url("http:///x"), None);
    }
}
