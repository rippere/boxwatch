//! Game guard: while a game runs, stop configured systemd units (e.g. a local inference
//! server and the daemons that feed it), freeze configured batch processes and pause an
//! animated wallpaper, then restore everything after a grace period. The decision core
//! (`Guard::tick`, `plan_enforce`, `plan_resume`) is pure; the daemon supplies a `World`.

use crate::exec::{Action, Scope};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Auto,
    On,
    Off,
    Hybrid,
}

impl Mode {
    /// The mode file holds one word. Missing, empty or unknown means auto, as before.
    pub fn parse(s: &str) -> Mode {
        match s.trim() {
            "on" => Mode::On,
            "off" => Mode::Off,
            "hybrid" => Mode::Hybrid,
            _ => Mode::Auto,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::On => "on",
            Mode::Off => "off",
            Mode::Hybrid => "hybrid",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Make sure everything is paused. `entering` is true on the first tick of a pause.
    /// `include_system` is false in hybrid mode: system units stay up.
    Enforce {
        include_system: bool,
        entering: bool,
    },
    Resume {
        reason: String,
    },
    Idle,
}

#[derive(Default, Debug)]
pub struct Guard {
    pub gaming: bool,
    /// When the game disappeared (0 = not counting), for the resume grace period.
    pub gone_since: u64,
}

impl Guard {
    pub fn tick(&mut self, mode: Mode, game: bool, now: u64, grace_cfg: u64) -> Step {
        let (want_paused, include_system, grace) = match mode {
            Mode::On => (true, true, 0),
            Mode::Off => (false, true, 0),
            Mode::Hybrid => (game, false, grace_cfg),
            Mode::Auto => (game, true, grace_cfg),
        };
        if want_paused {
            self.gone_since = 0;
            let entering = !self.gaming;
            self.gaming = true;
            return Step::Enforce { include_system, entering };
        }
        if !self.gaming {
            return Step::Idle;
        }
        if grace == 0 {
            self.gaming = false;
            self.gone_since = 0;
            return Step::Resume { reason: format!("mode={}", mode.name()) };
        }
        if self.gone_since == 0 {
            self.gone_since = now;
        }
        if now.saturating_sub(self.gone_since) >= grace {
            self.gaming = false;
            self.gone_since = 0;
            return Step::Resume { reason: format!("game exited +{grace}s") };
        }
        Step::Idle
    }
}

/// What the guard can see right now, gathered by the daemon.
#[derive(Default, Debug)]
pub struct World {
    /// The wallpaper command is configured and executable.
    pub wallpaper_cmd: bool,
    pub wallpaper_paused_marker: bool,
    pub wallpaper_running: bool,
    /// Processes matching the freeze pattern, as (pid, state); 'T' = already stopped.
    pub frozen: Vec<(u32, char)>,
    pub resume_hook: bool,
    /// (unit, active?)
    pub user_units: Vec<(String, bool)>,
    pub system_units: Vec<(String, bool)>,
}

/// Runs every tick while paused, so anything revived mid-game (by a watchdog, say) is
/// re-paused next tick. User units (consumers) stop before system units (the backend) so
/// none dies mid-request.
pub fn plan_enforce(include_system: bool, w: &World) -> Vec<Action> {
    let mut v = Vec::new();
    if w.wallpaper_cmd && w.wallpaper_running {
        v.push(Action::WallpaperPause);
    }
    v.extend(w.frozen.iter().filter(|(_, st)| *st != 'T').map(|(pid, _)| Action::Freeze(*pid)));
    v.extend(w.user_units.iter().filter(|(_, a)| *a).map(|(u, _)| Action::Stop(Scope::User, u.clone())));
    if include_system {
        v.extend(w.system_units.iter().filter(|(_, a)| *a).map(|(u, _)| Action::Stop(Scope::System, u.clone())));
    } else {
        v.extend(w.system_units.iter().filter(|(_, a)| !*a).map(|(u, _)| Action::KeepUp(u.clone())));
    }
    v
}

/// Backend first, then consumers, so their first request has somewhere to go. Starts are
/// unconditional (idempotent) so a restart mid-session still restores cleanly.
pub fn plan_resume(w: &World) -> Vec<Action> {
    let mut v = Vec::new();
    if w.wallpaper_cmd && w.wallpaper_paused_marker {
        v.push(Action::WallpaperResume);
    }
    v.extend(w.system_units.iter().map(|(u, _)| Action::Start(Scope::System, u.clone())));
    v.extend(w.user_units.iter().map(|(u, _)| Action::Start(Scope::User, u.clone())));
    v.extend(thaw(&w.frozen));
    if w.resume_hook {
        v.push(Action::ResumeHook);
    }
    v
}

pub fn thaw(frozen: &[(u32, char)]) -> Vec<Action> {
    frozen.iter().filter(|(_, st)| *st == 'T').map(|(pid, _)| Action::Thaw(*pid)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enforce(inc: bool, entering: bool) -> Step {
        Step::Enforce { include_system: inc, entering }
    }

    #[test]
    fn auto_pauses_once_then_keeps_enforcing() {
        let mut g = Guard::default();
        assert_eq!(g.tick(Mode::Auto, false, 100, 15), Step::Idle);
        assert_eq!(g.tick(Mode::Auto, true, 105, 15), enforce(true, true));
        assert_eq!(g.tick(Mode::Auto, true, 110, 15), enforce(true, false));
    }

    #[test]
    fn auto_waits_out_the_grace_period() {
        let mut g = Guard::default();
        g.tick(Mode::Auto, true, 100, 15);
        assert_eq!(g.tick(Mode::Auto, false, 105, 15), Step::Idle);
        assert_eq!(g.tick(Mode::Auto, false, 115, 15), Step::Idle);
        assert_eq!(g.tick(Mode::Auto, false, 120, 15), Step::Resume { reason: "game exited +15s".into() });
        assert_eq!(g.tick(Mode::Auto, false, 125, 15), Step::Idle);
    }

    #[test]
    fn game_returning_inside_grace_resets_the_clock() {
        let mut g = Guard::default();
        g.tick(Mode::Auto, true, 100, 15);
        g.tick(Mode::Auto, false, 105, 15);
        assert_eq!(g.tick(Mode::Auto, true, 110, 15), enforce(true, false));
        assert_eq!(g.tick(Mode::Auto, false, 115, 15), Step::Idle);
        assert_eq!(g.tick(Mode::Auto, false, 125, 15), Step::Idle);
        assert_eq!(g.tick(Mode::Auto, false, 130, 15), Step::Resume { reason: "game exited +15s".into() });
    }

    #[test]
    fn forced_modes_are_instant() {
        let mut g = Guard::default();
        assert_eq!(g.tick(Mode::On, false, 100, 15), enforce(true, true));
        assert_eq!(g.tick(Mode::Off, true, 105, 15), Step::Resume { reason: "mode=off".into() });
        assert_eq!(g.tick(Mode::Off, true, 110, 15), Step::Idle);
    }

    #[test]
    fn hybrid_keeps_system_units_and_switching_mid_game_works() {
        let mut g = Guard::default();
        assert_eq!(g.tick(Mode::Hybrid, true, 100, 15), enforce(false, true));
        assert_eq!(g.tick(Mode::Auto, true, 105, 15), enforce(true, false));
    }

    #[test]
    fn mode_file_parsing() {
        assert_eq!(Mode::parse("on\n"), Mode::On);
        assert_eq!(Mode::parse(""), Mode::Auto);
        assert_eq!(Mode::parse("garbage"), Mode::Auto);
        assert_eq!(Mode::parse(" hybrid "), Mode::Hybrid);
    }

    fn world() -> World {
        World {
            wallpaper_cmd: true,
            wallpaper_paused_marker: true,
            wallpaper_running: true,
            frozen: vec![(10, 'R'), (11, 'T')],
            resume_hook: true,
            user_units: vec![("indexer.service".into(), true), ("indexer@b.service".into(), false)],
            system_units: vec![("llm.service".into(), true)],
        }
    }

    #[test]
    fn enforce_touches_only_what_is_running() {
        assert_eq!(
            plan_enforce(true, &world()),
            vec![
                Action::WallpaperPause,
                Action::Freeze(10),
                Action::Stop(Scope::User, "indexer.service".into()),
                Action::Stop(Scope::System, "llm.service".into()),
            ]
        );
    }

    #[test]
    fn hybrid_enforce_never_stops_system_units_and_revives_them() {
        let mut w = world();
        assert!(!plan_enforce(false, &w).iter().any(|a| matches!(a, Action::Stop(Scope::System, _))));
        w.system_units = vec![("llm.service".into(), false)];
        assert!(plan_enforce(false, &w).contains(&Action::KeepUp("llm.service".into())));
    }

    #[test]
    fn nothing_configured_means_nothing_to_do() {
        assert!(plan_enforce(true, &World::default()).is_empty());
        assert!(plan_resume(&World::default()).is_empty());
        // The wallpaper player running is not enough without a command to pause it.
        let w = World { wallpaper_running: true, ..Default::default() };
        assert!(plan_enforce(true, &w).is_empty());
    }

    #[test]
    fn resume_restores_in_order() {
        assert_eq!(
            plan_resume(&world()),
            vec![
                Action::WallpaperResume,
                Action::Start(Scope::System, "llm.service".into()),
                Action::Start(Scope::User, "indexer.service".into()),
                Action::Start(Scope::User, "indexer@b.service".into()),
                Action::Thaw(11),
                Action::ResumeHook,
            ]
        );
    }
}
