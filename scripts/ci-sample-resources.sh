#!/usr/bin/env bash
# Sample memory, disk, load and docker usage on a CI runner while a long step
# runs, so a job the runner kills with "received a shutdown signal" leaves its
# last minutes in the step log (REL8-4188: the graph-examples differential is
# killed about 15 minutes in on most nights and the cause was not observable).
#
# Usage: scripts/ci-sample-resources.sh [INTERVAL_SECONDS] [OUT_FILE]
#   INTERVAL_SECONDS  default 30
#   OUT_FILE          also appended to this file (default: none), so an
#                     artifact upload can ship the series
# Run it in the background of the step, kill it by pid when the step's command
# ends:
#   scripts/ci-sample-resources.sh 30 "$out" & sampler=$!
#   trap 'kill $sampler 2>/dev/null' EXIT
#   cargo test ...
# One block per sample, every line prefixed `sample:` so it greps out of a log.
# Read-only; every probe tolerates a missing tool (no docker, no dmesg access).

interval="${1:-30}"
out="${2:-}"

emit() {
	if [ -n "$out" ]; then
		printf '%s\n' "$1" | tee -a "$out"
	else
		printf '%s\n' "$1"
	fi
}

while :; do
	{
		printf 'sample: %s\n' "$(date -u +%H:%M:%S)"
		printf 'sample: mem(MiB) %s\n' "$(free -m 2>/dev/null | awk '/^Mem:/ {print "total=" $2 " used=" $3 " avail=" $7}' || true)"
		printf 'sample: swap(MiB) %s\n' "$(free -m 2>/dev/null | awk '/^Swap:/ {print "used=" $3 " total=" $2}' || true)"
		printf 'sample: disk %s\n' "$(df -m --output=target,avail / "${GITHUB_WORKSPACE:-.}" 2>/dev/null | tail -n +2 | awk '{printf "%s avail=%sMiB; ", $1, $2}' || true)"
		printf 'sample: load %s\n' "$(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || true)"
		ps -eo rss,comm --sort=-rss 2>/dev/null | awk 'NR>1 && NR<=4 {printf "sample: top-rss %s MiB %s\n", int($1/1024), $2}' || true
		if command -v docker >/dev/null 2>&1; then
			timeout 10 docker stats --no-stream --format 'sample: docker {{.Name}} mem={{.MemUsage}} cpu={{.CPUPerc}}' 2>/dev/null || true
		fi
		dmesg 2>/dev/null | grep -iE 'out of memory|oom-kill|killed process' | tail -n 2 | sed 's/^/sample: dmesg /' || true
	} | while IFS= read -r line; do emit "$line"; done
	sleep "$interval"
done
