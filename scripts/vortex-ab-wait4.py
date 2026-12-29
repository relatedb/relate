#!/usr/bin/env python3
"""Measure one fresh child process's peak RSS, CPU and wall for the A/B harness.

The paired Vortex store A/B (`scripts/vortex-ab.sh`) needs, for every measured
process, the child's own maximum resident set size, its user and system CPU
seconds, and its wall clock. `time(1)` offers that only with GNU `-v` output
(absent on the hosted Linux runner) or BSD `-l` (not on every host), so the
harness measures through this wrapper instead: `os.wait4` returns the child's
own rusage on every POSIX host, and the one unit difference is normalized here
(`ru_maxrss` is kibibytes on Linux and bytes on macOS; the report is KiB).

usage: vortex-ab-wait4.py STATS_FILE -- COMMAND [ARG...]

Runs COMMAND once as a fresh child with this process's stdin, stdout and
stderr inherited, then writes `rss_kb user_s sys_s wall_s` to STATS_FILE on
one line and exits with the child's status (128+signal when the child was
killed). A child that cannot be spawned writes no stats and exits 127; a
stats file that cannot be written exits 126 after the child ran. The caller
treats either as a failed measurement.
"""

import os
import sys
import time


def parse(argv):
    if "--" not in argv:
        sys.exit("usage: vortex-ab-wait4.py STATS_FILE -- COMMAND [ARG...]")
    split = argv.index("--")
    stats, command = argv[:split], argv[split + 1 :]
    if len(stats) != 1 or not command:
        sys.exit("usage: vortex-ab-wait4.py STATS_FILE -- COMMAND [ARG...]")
    return stats[0], command


def rss_kb(usage):
    # ru_maxrss is kibibytes on Linux and bytes on macOS; the report is KiB
    # on every host, so a macOS sample is scaled down and a Linux one kept.
    if sys.platform == "darwin":
        return usage.ru_maxrss // 1024
    return usage.ru_maxrss


def main(argv):
    stats_path, command = parse(argv)
    # A pipe tells the parent whether the child got past exec: a child that
    # could not be spawned (bad command, permissions) exits 127 and leaves no
    # stats, so a failed measurement never reads as a real sample.
    read_fd, write_fd = os.pipe()
    started = time.monotonic()
    pid = os.fork()
    if pid == 0:
        os.close(read_fd)
        try:
            os.execvp(command[0], command)
        except OSError as error:
            os.write(2, f"vortex-ab-wait4: cannot run {command[0]}: {error}\n".encode())
            os.write(write_fd, b"1")
        finally:
            os._exit(127)
    os.close(write_fd)
    _, status, usage = os.wait4(pid, 0)
    spawn_failed = os.read(read_fd, 1) == b"1"
    os.close(read_fd)
    wall = time.monotonic() - started
    if spawn_failed:
        return 127
    if os.WIFSIGNALED(status):
        code = 128 + os.WTERMSIG(status)
    else:
        code = os.WEXITSTATUS(status)
    try:
        with open(stats_path, "w", encoding="utf-8") as handle:
            handle.write(
                "%d %.3f %.3f %.3f\n"
                % (rss_kb(usage), usage.ru_utime, usage.ru_stime, wall)
            )
    except OSError as error:
        print(f"vortex-ab-wait4: cannot write {stats_path}: {error}", file=sys.stderr)
        sys.exit(126)
    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
