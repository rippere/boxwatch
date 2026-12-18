//! "Is a game running?": one definition, used by both guards. The shell scripts this
//! replaced had three copies, and one had drifted (it missed Minecraft).

use std::time::Duration;

use crate::config::GameRule;
use crate::procscan::Proc;
use crate::util;

/// Basename of argv[0]: the program actually running, not text in its arguments.
fn program(cmd: &str) -> &str {
    let argv0 = cmd.split_whitespace().next().unwrap_or("");
    argv0.rsplit('/').next().unwrap_or(argv0)
}

/// See [`GameRule`]. The program check matters: a plain text match also hits anything whose
/// arguments contain the pattern, such as a watcher's own `pgrep -f 'reaper.*SteamLaunch AppId='`
/// (the old scripts saw about 150 false "games" a day that way).
pub fn rule_matches(rule: &GameRule, cmd: &str) -> bool {
    if !rule.programs.is_empty() && !rule.programs.iter().any(|p| p == program(cmd)) {
        return false;
    }
    let rest = if rule.after.is_empty() {
        cmd
    } else {
        match cmd.find(rule.after.as_str()) {
            Some(i) => &cmd[i + rule.after.len()..],
            None => return false,
        }
    };
    if rule.any.is_empty() {
        !rule.programs.is_empty()
    } else {
        rule.any.iter().any(|t| rest.contains(t.as_str()))
    }
}

pub fn proc_game(procs: &[Proc], rules: &[GameRule]) -> bool {
    procs.iter().any(|p| rules.iter().any(|r| rule_matches(r, &p.cmdline)))
}

/// Feral GameMode (titles launched via gamemoderun).
pub fn gamemode_active() -> bool {
    util::run_timeout("gamemoded", &["-s"], Duration::from_secs(3))
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("gamemode is active"))
        .unwrap_or(false)
}

/// The cheap /proc checks first; gamemoded (a subprocess) only if they miss.
pub fn game_running(procs: &[Proc], rules: &[GameRule], use_gamemode: bool) -> bool {
    proc_game(procs, rules) || (use_gamemode && gamemode_active())
}

/// Processes to freeze during a game, as (pid, state); state 'T' = stopped (frozen).
pub fn freeze_targets(procs: &[Proc], pattern: Option<&str>) -> Vec<(u32, char)> {
    let Some(pat) = pattern.filter(|p| !p.is_empty()) else { return Vec::new() };
    procs.iter().filter(|p| p.cmdline.contains(pat)).map(|p| (p.pid, p.state)).collect()
}

pub fn comm_running(procs: &[Proc], comm: &str) -> bool {
    !comm.is_empty() && procs.iter().any(|p| p.comm == comm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_game_rules;

    fn p(pid: u32, comm: &str, state: char, cmd: &str) -> Proc {
        Proc { pid, comm: comm.into(), state, cmdline: cmd.into() }
    }

    fn steam(cmd: &str) -> bool {
        rule_matches(&default_game_rules()[0], cmd)
    }

    fn minecraft(cmd: &str) -> bool {
        rule_matches(&default_game_rules()[1], cmd)
    }

    #[test]
    fn steam_reaper_detected_in_order_only() {
        assert!(steam("/opt/steam/ubuntu12_32/reaper SteamLaunch AppId=1091500 -- proton"));
        assert!(!steam("/opt/steam/ubuntu12_32/reaper"));
        assert!(!steam("SteamLaunch AppId=1 reaper"));
        assert!(!steam("steam -silent"));
    }

    #[test]
    fn searches_for_the_pattern_are_not_games() {
        // A watcher's own checks, caught mid-run by the /proc scan.
        assert!(!steam("pgrep -f reaper.*SteamLaunch AppId="));
        assert!(!minecraft(
            "pgrep -f java.*(org\\.prismlauncher\\.EntryPoint|org\\.multimc\\.EntryPoint|net.minecraft.client.main.Main)"
        ));
        assert!(!steam("grep -n reaper SteamLaunch AppId= notes.txt"));
        assert!(!minecraft("bash -c java -cp x net.minecraft.client.main.Main"));
    }

    #[test]
    fn minecraft_client_detected_server_not() {
        assert!(minecraft("/usr/lib/jvm/java-21/bin/java -Xmx4G -cp x org.prismlauncher.EntryPoint"));
        assert!(minecraft("java -cp a.jar net.minecraft.client.main.Main --version 1.21"));
        assert!(minecraft("javaw -cp a.jar org.multimc.EntryPoint"));
        assert!(!minecraft("java -jar server.jar nogui"));
        assert!(!minecraft("org.prismlauncher.EntryPoint java"));
    }

    #[test]
    fn custom_rules() {
        let prog_only = GameRule { programs: vec!["gzdoom".into()], ..Default::default() };
        assert!(rule_matches(&prog_only, "/usr/bin/gzdoom -iwad doom2.wad"));
        assert!(!rule_matches(&prog_only, "vim gzdoom.ini"));
        let text_only = GameRule { any: vec!["--fullscreen-game".into()], ..Default::default() };
        assert!(rule_matches(&text_only, "anything --fullscreen-game"));
        assert!(!rule_matches(&GameRule::default(), "anything"), "an empty rule never matches");
        assert!(proc_game(&[p(1, "gzdoom", 'R', "gzdoom")], &[prog_only]));
        assert!(!proc_game(&[p(1, "gzdoom", 'R', "gzdoom")], &[]));
    }

    #[test]
    fn freeze_targets_and_wallpaper() {
        let procs = vec![
            p(10, "whisper-cli", 'R', "whisper-cli -t 8 -m /srv/asr/models/ggml.bin -f a.wav"),
            p(11, "whisper-cli", 'T', "whisper-cli -m /srv/asr/models/x.bin"),
            p(12, "whisper-cli", 'R', "whisper-cli -m /other/models/x.bin"),
            p(13, "mpvpaper", 'S', "mpvpaper -o loop DP-1 x.mp4"),
        ];
        assert_eq!(freeze_targets(&procs, Some("-m /srv/asr/models/")), vec![(10, 'R'), (11, 'T')]);
        assert!(freeze_targets(&procs, None).is_empty());
        assert!(freeze_targets(&procs, Some("")).is_empty(), "an empty pattern must not match everything");
        assert!(comm_running(&procs, "mpvpaper"));
        assert!(!comm_running(&procs, ""));
        assert!(!proc_game(&procs, &default_game_rules()));
        assert!(!game_running(&procs, &default_game_rules(), false));
    }
}
