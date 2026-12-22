#!/usr/bin/env python3
"""Container health check for the monitor.

Healthy means the block watcher is processing blocks: every network that an
unpaused monitor watches has had its data/<slug>_last_block.txt rewritten since
this container started, and within the last HEALTHCHECK_MAX_AGE_SECONDS. The
watcher rewrites that file at the end of every tick (the network's
cron_schedule, every 5 to 12 s today), whether or not the tick found new blocks.

The start-time condition matters because /app/data is a volume and outlives the
container: the previous one's last writes are still recent when this one starts, so
freshness alone would report a monitor that never processed a block as healthy.

Run as the container's health check. Exit 0 healthy,
1 unhealthy; the reason goes to stdout.
"""

import json
import os
import sys
import time
from pathlib import Path

DATA_DIR = Path(os.environ.get("HEALTHCHECK_DATA_DIR", "/app/data"))
MONITORS_DIR = Path(os.environ.get("HEALTHCHECK_MONITORS_DIR", "/app/config/monitors"))
MAX_AGE_SECONDS = float(os.environ.get("HEALTHCHECK_MAX_AGE_SECONDS", "300"))
# A network volume sets mtime from the server's clock, not the container's.
CLOCK_SKEW_SECONDS = 5.0


def watched_networks(monitors_dir: Path) -> set:
    """Network slugs watched by at least one unpaused monitor."""
    slugs = set()
    for path in sorted(monitors_dir.glob("*.json")):
        monitor = json.loads(path.read_text())
        if not monitor.get("paused", False):
            slugs.update(monitor.get("networks", []))
    return slugs


def container_start_time(proc: Path = Path("/proc")) -> float:
    """Epoch seconds at which PID 1 (the monitor) started.

    /proc/1/stat field 22 is the start time in clock ticks after boot, and
    /proc/stat's btime is the boot time.
    """
    stat = (proc / "1" / "stat").read_text()
    # The command name (field 2) is parenthesised and may contain spaces.
    fields = stat[stat.rindex(")") + 2:].split()
    start_ticks = int(fields[19])
    btime = next(
        int(line.split()[1])
        for line in (proc / "stat").read_text().splitlines()
        if line.startswith("btime ")
    )
    return btime + start_ticks / os.sysconf("SC_CLK_TCK")


def check(data_dir: Path, networks: set, started_at: float, now: float, max_age: float):
    """Return a list of problems; empty means healthy."""
    problems = []
    for slug in sorted(networks):
        path = data_dir / f"{slug}_last_block.txt"
        try:
            mtime = path.stat().st_mtime
        except FileNotFoundError:
            problems.append(f"{slug}: no {path.name} yet")
        else:
            if mtime < started_at - CLOCK_SKEW_SECONDS:
                problems.append(f"{slug}: not written since this container started")
            elif now - mtime > max_age:
                problems.append(f"{slug}: last written {now - mtime:.0f}s ago (limit {max_age:.0f}s)")
    return problems


def main() -> int:
    networks = watched_networks(MONITORS_DIR)
    problems = check(DATA_DIR, networks, container_start_time(), time.time(), MAX_AGE_SECONDS)
    if problems:
        print("unhealthy: " + "; ".join(problems))
        return 1
    print(f"healthy: {', '.join(sorted(networks)) or 'no unpaused monitors'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
