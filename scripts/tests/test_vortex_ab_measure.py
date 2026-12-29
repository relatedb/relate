"""The A/B harness's per-process resource wrapper (scripts/vortex-ab-wait4.py).

A real measurement cannot run in a unit test, so the wrapper is fed children
whose resource use is known: a fixed allocation (peak RSS) and a two-thread
busy loop (user+sys CPU). The assertions are the platform-invariant facts —
the wrapper reports that child's own numbers, in KiB and seconds — with
tolerances wide enough for a loaded shared box. The CPU-over-wall ratio the
harness judges (>= 1.5) is a quiet-host property and is not asserted here.
"""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from script_loader import ROOT

WRAPPER = ROOT / "scripts" / "vortex-ab-wait4.py"
ALLOC_MIB = 64
PAGE = 4096
BUSY_S = 0.4


def measure(command):
    """Run one command through the wrapper: (exit status, stats or None)."""
    with tempfile.TemporaryDirectory() as tmp:
        stats = Path(tmp) / "stats"
        proc = subprocess.run(
            [sys.executable, str(WRAPPER), str(stats), "--", *command],
            capture_output=True,
            text=True,
            timeout=120,
        )
        if not stats.exists():
            return proc.returncode, None
        rss, user, system, wall = stats.read_text().split()
        return proc.returncode, (int(rss), float(user), float(system), float(wall))


def python(code):
    return [sys.executable, "-c", code]


MEMORY_CHILD = f"""
buffer = bytearray({ALLOC_MIB} << 20)
for offset in range(0, len(buffer), {PAGE}):
    buffer[offset] = 1
"""

TWO_THREAD_CHILD = f"""
import threading, time

def spin():
    end = time.thread_time() + {BUSY_S}
    while time.thread_time() < end:
        pass

threads = [threading.Thread(target=spin) for _ in range(2)]
for thread in threads:
    thread.start()
for thread in threads:
    thread.join()
"""

SINGLE_THREAD_CHILD = f"""
import time

end = time.thread_time() + {BUSY_S}
while time.thread_time() < end:
    pass
"""


class Wait4Measure(unittest.TestCase):
    def test_known_allocation_is_reported_in_kib(self):
        code, stats = measure(python(MEMORY_CHILD))
        self.assertEqual(code, 0)
        rss_kb, user, system, wall = stats
        # The allocation must be resident (a byte-vs-KiB mix-up on macOS
        # would report 1024x the truth and fail the ceiling) and the
        # interpreter's own footprint must not swamp it.
        self.assertGreaterEqual(rss_kb, ALLOC_MIB * 1024)
        self.assertLessEqual(rss_kb, (ALLOC_MIB + 256) * 1024)
        self.assertGreaterEqual(user, 0.0)
        self.assertGreaterEqual(system, 0.0)
        self.assertGreater(wall, 0.0)

    def test_two_thread_busy_loop_cpu_is_the_sum_of_both_threads(self):
        code, stats = measure(python(TWO_THREAD_CHILD))
        self.assertEqual(code, 0)
        _, user, system, wall = stats
        cpu = user + system
        # Two threads each burn BUSY_S of their own CPU: the sum lands near
        # 2*BUSY_S however the scheduler interleaves them. Sys time grows
        # with contention, hence the loose ceiling.
        self.assertGreaterEqual(cpu, 2 * BUSY_S * 0.75)
        self.assertLessEqual(cpu, 2 * BUSY_S * 2.5)
        self.assertGreaterEqual(wall, BUSY_S * 0.5)

    def test_each_invocation_reports_only_its_own_child(self):
        # One fresh wrapper process per run, so the single-thread child's CPU
        # is not inflated by the two-thread child measured before it.
        _, single = measure(python(SINGLE_THREAD_CHILD))
        _, two = measure(python(TWO_THREAD_CHILD))
        single_cpu = single[1] + single[2]
        two_cpu = two[1] + two[2]
        self.assertGreaterEqual(single_cpu, BUSY_S * 0.5)
        self.assertLessEqual(single_cpu, BUSY_S * 2.5)
        self.assertGreaterEqual(two_cpu, single_cpu * 1.2)
        self.assertLessEqual(two_cpu, single_cpu * 4.0)

    def test_child_exit_status_is_propagated(self):
        code, stats = measure(python("raise SystemExit(3)"))
        self.assertEqual(code, 3)
        self.assertIsNotNone(stats)

    def test_a_command_that_cannot_be_spawned_writes_no_stats(self):
        code, stats = measure(["/nonexistent-vortex-ab-wait4-test"])
        self.assertEqual(code, 127)
        self.assertIsNone(stats)


if __name__ == "__main__":
    unittest.main()
