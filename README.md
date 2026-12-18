# boxwatch

A small Rust daemon that keeps an eye on a Linux workstation with NVIDIA GPUs. It does
three jobs that used to be three separate polling scripts:

| Module | What it does |
|---|---|
| **blackbox** | Every 5 s, appends and fsyncs one line of GPU power/temperature/utilisation, NVMe temperatures, free memory, swap and load, plus any kernel warnings, to a daily log. If the machine hard-hangs, the last lines before the hang are on disk. |
| **vram** | Watches free memory on one GPU. Alerts once when it drops below a warning level and once at a critical level. At critical, it can kill "orphans": processes still holding GPU memory after their binary was replaced by a package upgrade. |
| **game** | While a game runs, stops a configurable list of systemd units (on my machine: a local LLM server and the indexing daemons that feed it), freezes configured batch processes with SIGSTOP, and pauses an animated wallpaper. After the game exits and a grace period passes, it puts everything back. |

## Why it exists

The three scripts it replaced (two bash, one Python) each ran on a timer loop. Every few
seconds they forked `nvidia-smi`, two or three `pgrep -f`, `journalctl` and `gamemoded`.
Together they used about **4% of one CPU core**, almost all of it process startup, on a
machine that was supposed to be idle. boxwatch does all three jobs at about **0.5%**
(measured with systemd's `CPUUsageNSec` over the unit's lifetime on the same machine).

There were correctness problems too:

- Each script had its own copy of "is a game running?", and the copies had drifted. One
  of them did not know about Minecraft.
- The game check was `pgrep -f 'reaper.*SteamLaunch AppId='`, which matches any process
  whose *arguments* contain that text. That includes the VRAM script's identical `pgrep`.
  So several times a day the game guard stopped services for about 30 s with no game
  running. boxwatch checks the program name (argv[0]) first and only then the arguments.
- The black box called `nvidia-smi` inline. A wedged GPU can hang `nvidia-smi`, and the
  logger would hang with it, at the exact moment it exists to record.

## How it works

```
                ┌──────────── boxwatch watch ─────────────┐
  NVML ───────▶ │ gpu thread      (a wedged GPU stalls     │
                │                  only this thread)       │
  /sys, /proc ─▶│ host thread     (hwmon reads can block)  │
  journalctl -f▶│ journal thread  (one child, kept open)   │──▶ <dir>/<date>.log (fsync)
                │ blackbox thread (composes + writes)      │
                │ guard thread    (one /proc walk per tick │──▶ systemctl / signals /
                │                  → game + VRAM decisions)│    notify-send
                └──────────────────────────────────────────┘
```

- **NVML directly** (`nvml-wrapper`), no `nvidia-smi` process per sample. NVML is loaded at
  runtime, so the binary builds and its tests run on machines without an NVIDIA driver.
- **One /proc walk per tick**, shared by game detection, the freeze list and the wallpaper
  check. This replaced two or three `pgrep -f` forks per script per tick.
- **One long-lived `journalctl -f -k -p warning`** child feeding a bounded queue, instead of
  a new `journalctl` every 5 s. `PR_SET_PDEATHSIG` makes it exit with the daemon.
- **Slow sources get their own threads.** NVML and hwmon reads can block, so each runs
  on its own thread. If a reading doesn't arrive in time, the black box writes
  `gpu=STALL(timeout,last=12s)` and keeps going. The stall is recorded instead of
  freezing the recorder.
- **`panic = "abort"` plus `Restart=always`.** A panic on any thread kills the process, and
  systemd restarts it clean. The alternative is a daemon that looks healthy while one of
  its threads is dead.
- **Decisions are pure functions, actions are data.** `Guard::tick(mode, game, now)`,
  `plan_enforce`, `plan_resume` and `VramState::observe` take plain values and return an
  `Action` list. A separate `Executor` either performs each action or, in shadow mode,
  only logs it. Almost all of the logic is unit-tested without touching the system.
- **Signals are re-checked right before they're sent.** The process to kill must still
  have the same deleted `/proc/<pid>/exe`, and the process to freeze must still have a
  command line that matches the pattern. A pid that was reused in between is left alone.
- **Shutdown thaws.** On SIGTERM the daemon gives the current guard tick up to 10 s, then
  SIGCONTs anything it froze, so a restart never leaves a job stopped.
- **The black box only writes to the disk you meant.** With `require_mount` set, it writes
  only while that path is a real mount point. If the external drive is missing, the
  logs don't end up in the empty mountpoint directory on the root disk.

## Shadow mode: how it replaced the scripts

The scripts were running and doing their jobs. Replacing all three at once would have
meant trusting a rewrite with stopping services and killing processes, so the cutover
went one module at a time:

1. Every module starts in **shadow**. It makes the same decisions as live mode and logs
   each action to `decisions.log` as a `would ...` line, but it never stops a unit, sends
   a signal, kills a process or shows a notification. The shadow black box writes
   to its own directory next to the old one.
2. boxwatch ran beside the old scripts for days. `scripts/shadow_compare.py` paired
   boxwatch's decisions with what the old scripts actually did, from their journal and
   logs, and reported every event that only one side saw. It also compared black box line
   counts per day and printed CPU use per unit.
3. A module is cut over only after the comparison comes back clean over enough real
   events. Zero gaming sessions counts as "not enough evidence", not as a pass. The order
   is black box first (it only writes files), then VRAM, then the game guard. Each step
   is a one-line drop-in, and rolling back means deleting that line:

   ```sh
   mkdir -p ~/.config/systemd/user/boxwatch.service.d
   printf '[Service]\nEnvironment=BOXWATCH_LIVE=blackbox\n' \
     > ~/.config/systemd/user/boxwatch.service.d/live.conf
   systemctl --user disable --now old-blackbox.service
   systemctl --user daemon-reload && systemctl --user restart boxwatch
   ```

Shadow mode caught bugs in boxwatch before they could do anything:

- The first version's /proc scan saw the old guard's `pgrep -f 'reaper.*SteamLaunch AppId='`
  mid-run and took it for a game. That happened about 150 times a day, and if the module
  had been live, each one would have stopped services. Detection now requires argv[0] to be
  the launcher itself (`reaper` for Steam, `java`/`javaw` for Minecraft).
- Because shadow mode never changes anything, the same planned actions came back on every
  5 s tick, and `decisions.log` grew fast enough to rotate away the evidence the comparison
  reads. Shadow now logs each would-be action once per gaming session.

It also caught the old guard's false alarms. A pause the old guard made while the GPU
stayed idle in the black box (under 30% utilisation; real sessions start at 74–100%) is
counted against the old guard, not as a boxwatch mismatch.

At the time of writing, the black box is live and the VRAM and game guards are still
in shadow.

## Install

Linux only. NVIDIA GPUs via NVML. systemd for the unit management features.

```sh
cargo build --release
install -Dm755 target/release/boxwatch ~/.local/bin/boxwatch
install -Dm644 config.example.toml ~/.config/boxwatch/config.toml   # then edit it
install -Dm644 systemd/boxwatch.service ~/.config/systemd/user/boxwatch.service
systemctl --user daemon-reload && systemctl --user enable --now boxwatch
boxwatch status
```

The example unit runs as a user service and starts with every module in shadow mode.
Read `decisions.log` for a while before turning anything live. Stopping *system* units
from a user service needs a polkit rule that allows your user to manage those units.

## Configuration

`config.example.toml` documents every key. As shipped, it is identical to the built-in
defaults, and with those defaults nothing gets paused, frozen or killed until you list it.
The file is looked up at `--config PATH`, then `$BOXWATCH_CONFIG`, then
`$XDG_CONFIG_HOME/boxwatch/config.toml`. Unknown keys and unreadable files stop startup
with an error instead of falling back to defaults without telling you.

```toml
[gpu]
bus_id = "00000000:01:00.0"          # GPU the VRAM guard watches (default: index 0)

[blackbox]
dir = "/data/crash-blackbox"         # put it on a different disk from root
require_mount = "/data"

[game]
system_units = ["llm-server.service"]               # stopped in auto/on, kept up in hybrid
user_units = ["indexer.service"]
user_units_command = ["~/bin/list-indexers"]       # optional: re-read at every pause

[[game.detect]]                                    # replaces the Steam + Minecraft defaults
name = "steam"
programs = ["reaper"]
after = "reaper"
any = ["SteamLaunch AppId="]

[game.freeze]
cmdline_contains = "-m /srv/asr/models/"           # SIGSTOP these during games
resume_command = "~/bin/process-backlog"
resume_wait_url = "http://127.0.0.1:8080/health"   # wait for this before running it
```

`BOXWATCH_LIVE=blackbox,vram,game` (or `all`) overrides the `live` list, so modules can be
cut over from a systemd drop-in without editing the config.

## Commands

```
boxwatch watch                                  # the daemon
boxwatch status                                 # mode, game detected, GPUs, unit states
boxwatch game on|off|hybrid|auto|toggle|status  # on/off force; hybrid keeps system units up
boxwatch vram status|reap|kill-orphans          # GPU memory and clients; list/kill orphans
boxwatch config                                 # where the config came from, resolved
```

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                                      # no GPU, systemd or root needed
cargo deny check
python3 -m unittest discover -s scripts         # shadow_compare.py
```

The tests need a Linux `/proc` and nothing else. They never initialise NVML, never call
`systemctl`, and never run `gamemoded`.

Known differences from the scripts it replaced: NVML process lists merge graphics and
compute clients per pid, and a GPU stall shows up as a `gpu=STALL(...)` token instead of
blocking the whole line.

## License

MIT
