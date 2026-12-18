#!/usr/bin/env python3
"""Compare boxwatch's shadow decisions with what the watchers it replaces actually did.

While a module runs in shadow mode, boxwatch logs every decision it would make to
decisions.log. This script pairs those with the old watchers' own records over the same
window and prints mismatches, so a module is cut over only once the two agree.

  scripts/shadow_compare.py --old-game-unit old-game-guard.service \\
      --old-vram-log ~/.local/state/vram-guard/vram.log \\
      --blackbox-dir /data/crash-blackbox --gpu-index 1

Game guard: "pause requested" / "resuming services" lines in the old guard's user-unit
journal vs boxwatch's (tolerance 15 s). VRAM guard: CRIT/WARN/RECOVERED/ORPHAN lines in
the old guard's log (tolerance 35 s). Black box: per-day line counts, old dir vs shadow dir.
Also prints CPU use (% of one core since start) per user unit.

A pause the old guard made while the watched GPU stayed idle (per the black box) is
counted as the old guard's false alarm, not a mismatch: its `pgrep -f` matched other
watchers' identical `pgrep -f` command lines.

Ready to cut a module over when it shows 0 mismatches over enough real events (game: at
least a few gaming sessions; zero sessions is "not enough evidence", never a pass).
Standard library only.
"""
import argparse
import datetime as dt
import os
import re
import subprocess
import time
from pathlib import Path

KINDS = ("pause", "resume", "CRIT", "WARN", "RECOVERED", "ORPHAN")
TOLERANCE = {"pause": 15, "resume": 15, "CRIT": 35, "WARN": 35, "RECOVERED": 35, "ORPHAN": 35}
STAMP = r"(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d)"


def local_ts(s):
    return dt.datetime.strptime(s, "%Y-%m-%d %H:%M:%S").timestamp()


def lines_of(p):
    """A log and its rotated predecessor (<name>.1), oldest first."""
    out = []
    for q in (Path(str(p) + ".1"), Path(p)):
        try:
            out += q.read_text(errors="replace").splitlines()
        except OSError:
            pass
    return out


def empty_events():
    return {k: [] for k in KINDS}


def boxwatch_events(lines, since):
    """Events from boxwatch's decisions.log lines: `<date> <time> [module] live|SHADOW msg`."""
    ev = empty_events()
    for line in lines:
        m = re.match(STAMP + r" \[(\w+)\] (\S+) (.*)", line)
        if not m or local_ts(m[1]) < since:
            continue
        t, mod, msg = local_ts(m[1]), m[2], m[4]
        if mod == "game" and msg.startswith("pause requested"):
            ev["pause"].append(t)
        elif mod == "game" and msg.startswith("resuming services"):
            ev["resume"].append(t)
        elif mod == "vram" and msg.split(" ", 1)[0] in ev:
            ev[msg.split(" ", 1)[0]].append(t)
    return ev


def old_game_events(journal_text, ev):
    """Add pause/resume events from `journalctl -o short-unix` output of the old guard."""
    for line in journal_text.splitlines():
        try:
            t = float(line.split(" ", 1)[0])
        except ValueError:
            continue
        if "pause requested" in line:
            ev["pause"].append(t)
        elif "resuming services" in line:
            ev["resume"].append(t)
    return ev


def old_vram_events(lines, since, ev):
    """Add CRIT/WARN/RECOVERED/ORPHAN events from the old VRAM guard's log (`<stamp> KIND ...`)."""
    for line in lines:
        m = re.match(STAMP + r" (\w+)( reaped)?", line)
        if m and not m[3] and m[2] in ev and local_ts(m[1]) >= since:
            ev[m[2]].append(local_ts(m[1]))
    return ev


def gpu_busy(t, lines_for_day, idx, busy_pct=30):
    """Did GPU `idx` do real work around t? Read from black box lines (`HH:MM:SS ... gpuN=P/T/U%`)."""
    day = dt.datetime.fromtimestamp(t)
    lo, hi = t - 5, t + 40
    for line in lines_for_day(day):
        m = re.match(rf"(\d\d:\d\d:\d\d) .*gpu{idx}=[^ ]*/(\d+)%", line)
        if not m:
            continue
        ts = dt.datetime.combine(day.date(), dt.time.fromisoformat(m[1])).timestamp()
        if lo <= ts <= hi and int(m[2]) >= busy_pct:
            return True
    return False


def drop_false_alarms(old, new, busy):
    """Remove old-guard pauses that boxwatch did not make and that had an idle GPU (busy(t)
    is False), plus the resume that followed each. Returns the removed pause times."""
    dropped = []
    for t in list(old["pause"]):
        if not any(abs(u - t) <= TOLERANCE["pause"] for u in new["pause"]) and not busy(t):
            dropped.append(t)
            old["pause"].remove(t)
            nxt = [r for r in old["resume"] if 0 <= r - t <= 300]
            if nxt:
                old["resume"].remove(min(nxt))
    return dropped


def pair(old, new, tol):
    """Greedy nearest-neighbour pairing within tol seconds -> (matched, old_only, new_only)."""
    used, only_old = [False] * len(new), []
    for t in sorted(old):
        best = None
        for i, u in enumerate(new):
            if not used[i] and abs(u - t) <= tol and (best is None or abs(u - t) < abs(new[best] - t)):
                best = i
        if best is None:
            only_old.append(t)
        else:
            used[best] = True
    only_new = [u for i, u in enumerate(new) if not used[i]]
    return len(old) - len(only_old), only_old, only_new


def verdict(mismatches, games):
    if mismatches:
        return f"{mismatches} mismatched events — read them before cutting over"
    if games == 0:
        return "not enough evidence: no gaming session since the window start — play a game, then re-run"
    return f"no mismatches over {games} gaming session(s) — game guard ready to cut over"


def window_start(decision_lines):
    """The last 'evidence reset' line (written when a fix invalidates earlier shadow
    decisions), else the first 'started' line, else None."""
    def stamps(word):
        return [local_ts(m[1]) for m in (re.match(STAMP + rf" \[box\] \S+ {word}", l) for l in decision_lines) if m]
    resets = stamps("evidence reset")
    if resets:
        return resets[-1]
    starts = stamps("started")
    return min(starts) if starts else None


def fmt(ts):
    return ", ".join(dt.datetime.fromtimestamp(t).strftime("%m-%d %H:%M:%S") for t in ts[:5]) + (" ..." if len(ts) > 5 else "")


def count_lines(p):
    try:
        ls = Path(p).read_text(errors="replace").splitlines()
    except OSError:
        return "-", "-"
    k = sum(1 for x in ls if x.startswith("  K "))
    return len(ls) - k, k


def blackbox_counts(old_dir, shadow_dir, since):
    rows = []
    for f in sorted(Path(shadow_dir).glob("*.log")):
        try:
            if dt.datetime.strptime(f.stem, "%Y-%m-%d").timestamp() + 86400 < since:
                continue
        except ValueError:
            continue
        rows.append((f.stem, count_lines(Path(old_dir) / f.name), count_lines(f)))
    return rows


def cpu_pct(unit):
    out = subprocess.run(["systemctl", "--user", "show", unit, "-p",
                          "CPUUsageNSec,ActiveEnterTimestampMonotonic,ActiveState"],
                         capture_output=True, text=True).stdout
    d = dict(l.split("=", 1) for l in out.splitlines() if "=" in l)
    if d.get("ActiveState") != "active" or not d.get("CPUUsageNSec", "").isdigit():
        return None
    up = time.clock_gettime(time.CLOCK_MONOTONIC) - int(d["ActiveEnterTimestampMonotonic"]) / 1e6
    return int(d["CPUUsageNSec"]) / 1e9 / up * 100 if up > 0 else None


def main():
    state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--since", help='local time "YYYY-MM-DD HH:MM" (default: last evidence reset, else first start)')
    ap.add_argument("--decisions", default=state / "boxwatch/decisions.log", type=Path,
                    help="boxwatch's decisions.log (default: $XDG_STATE_HOME/boxwatch/decisions.log)")
    ap.add_argument("--old-game-unit", help="user unit of the old game guard, read from the journal")
    ap.add_argument("--old-vram-log", type=Path, help="log file of the old VRAM guard")
    ap.add_argument("--blackbox-dir", type=Path, help="the old black box's directory of <date>.log files")
    ap.add_argument("--shadow-dir", type=Path,
                    help="boxwatch's shadow black box dir (default: <blackbox-dir>/boxwatch-shadow)")
    ap.add_argument("--gpu-index", default="0", help="index of the watched GPU in black box lines (default 0)")
    ap.add_argument("--cpu-units", nargs="*", default=["boxwatch"], help="user units to report CPU for")
    a = ap.parse_args()

    decisions = lines_of(a.decisions)
    since = dt.datetime.strptime(a.since, "%Y-%m-%d %H:%M").timestamp() if a.since else window_start(decisions)
    if since is None:
        print(f"boxwatch has not started yet (no 'started' line in {a.decisions})")
        return
    new = boxwatch_events(decisions, since)
    old = empty_events()
    if a.old_game_unit:
        j = subprocess.run(["journalctl", "--user", "-u", a.old_game_unit, "--since", f"@{int(since)}",
                            "-o", "short-unix", "--no-pager"], capture_output=True, text=True).stdout
        old_game_events(j, old)
    if a.old_vram_log:
        old_vram_events(lines_of(a.old_vram_log), since, old)
    print(f"since {dt.datetime.fromtimestamp(since):%Y-%m-%d %H:%M}\n")

    if a.blackbox_dir:
        def day_lines(day):
            return lines_of(a.blackbox_dir / f"{day:%Y-%m-%d}.log")
        false_alarms = drop_false_alarms(old, new, lambda t: gpu_busy(t, day_lines, a.gpu_index))
        if false_alarms:
            print(f"old guard false alarms (watched GPU idle, not counted): {len(false_alarms)} at {fmt(false_alarms)}\n")

    bad = 0
    for kind in KINDS:
        matched, only_old, only_new = pair(old[kind], new[kind], TOLERANCE[kind])
        bad += len(only_old) + len(only_new)
        flag = "ok" if not (only_old or only_new) else "MISMATCH"
        print(f"{flag:8} {kind:10} matched={matched} old-only={len(only_old)} boxwatch-only={len(only_new)}")
        if only_old:
            print(f"           old-only at {fmt(only_old)}")
        if only_new:
            print(f"           boxwatch-only at {fmt(only_new)}")
    print(f"\nreal gaming sessions seen by the old guard: {len(old['pause'])}")

    if a.blackbox_dir:
        shadow = a.shadow_dir or a.blackbox_dir / "boxwatch-shadow"
        print("\nblack box lines per day, main/K (old dir vs shadow dir; after cutover the old dir is boxwatch's):")
        for day, o, s in blackbox_counts(a.blackbox_dir, shadow, since):
            print(f"  {day}  old {o[0]}/{o[1]}  shadow {s[0]}/{s[1]}")
    print("\nCPU (% of one core since unit start):")
    for u in a.cpu_units:
        c = cpu_pct(u if "." in u else u + ".service")
        print(f"  {u:18} {'not running' if c is None else f'{c:.2f}%'}")
    print(f"\nverdict: {verdict(bad, len(old['pause']))}")


if __name__ == "__main__":
    main()
