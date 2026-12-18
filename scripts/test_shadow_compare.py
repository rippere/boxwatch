"""Tests for shadow_compare.py's pure parts. Run: python3 -m unittest discover -s scripts"""
import datetime as dt
import unittest

import shadow_compare as sc


def ts(s):
    return sc.local_ts(s)


class Pairing(unittest.TestCase):
    def test_pairs_within_tolerance_nearest_first(self):
        matched, only_old, only_new = sc.pair([100, 200], [105, 190, 400], 15)
        self.assertEqual((matched, only_old, only_new), (2, [], [400]))

    def test_each_new_event_pairs_once(self):
        self.assertEqual(sc.pair([100, 101], [100], 15), (1, [101], []))

    def test_outside_tolerance_is_a_mismatch(self):
        self.assertEqual(sc.pair([100], [116], 15), (0, [100], [116]))


class Verdict(unittest.TestCase):
    def test_mismatches_block(self):
        self.assertIn("2 mismatched", sc.verdict(2, 5))

    def test_zero_sessions_is_not_a_pass(self):
        v = sc.verdict(0, 0)
        self.assertIn("not enough evidence", v)
        self.assertNotIn("ready", v)

    def test_clean_run_is_ready(self):
        self.assertIn("ready to cut over", sc.verdict(0, 3))


class Parsing(unittest.TestCase):
    LINES = [
        "2026-11-23 10:00:00 [box] SHADOW started; live modules: none (all shadow)",
        "2026-11-23 10:05:00 [game] SHADOW pause requested (mode=auto) -> freeing GPU",
        "2026-11-23 10:05:00 [game] SHADOW would paused (user)   indexer.service",
        "2026-11-23 11:00:00 [game] SHADOW resuming services (game exited +15s)",
        "2026-11-23 11:10:00 [vram] SHADOW WARN free=1000MiB used=11000MiB",
        "2026-11-23 11:11:00 [vram] SHADOW CRIT free=500MiB used=11500MiB peak=11500MiB",
        "garbage",
    ]

    def test_boxwatch_events(self):
        ev = sc.boxwatch_events(self.LINES, 0)
        self.assertEqual(ev["pause"], [ts("2026-11-23 10:05:00")])
        self.assertEqual(ev["resume"], [ts("2026-11-23 11:00:00")])
        self.assertEqual(len(ev["WARN"]), 1)
        self.assertEqual(len(ev["CRIT"]), 1)
        self.assertEqual(sc.boxwatch_events(self.LINES, ts("2026-11-23 10:30:00"))["pause"], [])

    def test_window_starts_at_last_reset_else_first_start(self):
        self.assertEqual(sc.window_start(self.LINES), ts("2026-11-23 10:00:00"))
        reset = self.LINES + ["2026-11-24 09:00:00 [box] live evidence reset: fixed detection"]
        self.assertEqual(sc.window_start(reset), ts("2026-11-24 09:00:00"))
        self.assertIsNone(sc.window_start(["nothing here"]))

    def test_old_logs(self):
        ev = sc.old_game_events("1763892300.5 host guard[1]: pause requested\nnot a stamp\n"
                                "1763895600.0 host guard[1]: resuming services\n", sc.empty_events())
        self.assertEqual((ev["pause"], ev["resume"]), ([1763892300.5], [1763895600.0]))
        ev = sc.old_vram_events(["2026-11-23 11:10:05 WARN free=1000",
                                 "2026-11-23 11:12:00 ORPHAN reaped pid=4",
                                 "2026-11-23 11:13:00 ORPHAN pid=4"], 0, sc.empty_events())
        self.assertEqual(len(ev["WARN"]), 1)
        self.assertEqual(len(ev["ORPHAN"]), 1, "'reaped' follow-up lines are not separate events")


class FalseAlarms(unittest.TestCase):
    def test_idle_gpu_pauses_are_dropped_with_their_resume(self):
        old = {**sc.empty_events(), "pause": [100.0, 1000.0], "resume": [160.0, 1100.0]}
        new = {**sc.empty_events(), "pause": [1002.0]}
        dropped = sc.drop_false_alarms(old, new, busy=lambda t: False)
        self.assertEqual(dropped, [100.0])
        self.assertEqual((old["pause"], old["resume"]), ([1000.0], [1100.0]))

    def test_busy_gpu_pauses_are_kept(self):
        old = {**sc.empty_events(), "pause": [100.0], "resume": [160.0]}
        self.assertEqual(sc.drop_false_alarms(old, sc.empty_events(), busy=lambda t: True), [])
        self.assertEqual(old["pause"], [100.0])

    def test_gpu_busy_reads_blackbox_lines(self):
        t = ts("2026-11-23 10:05:00")
        lines = ["10:05:10 gpu0=30.00W/40C/2% gpu1=180.00W/70C/95% nvme0=40C",
                 "10:20:00 gpu0=30.00W/40C/99% gpu1=20.00W/40C/0%"]

        def day(d):
            return lines if d.date() == dt.date(2026, 11, 23) else []

        self.assertTrue(sc.gpu_busy(t, day, "1"))
        self.assertFalse(sc.gpu_busy(t, day, "0"), "gpu0 was busy, but outside the window")


if __name__ == "__main__":
    unittest.main()
