"""Container health check: healthy only once every
watched network's last-block file was written by this container, recently."""

import json
import os

import healthcheck as hc

STARTED = 1_000_000.0


def _monitor(tmp_path, name, networks, paused=False):
    d = tmp_path / "monitors"
    d.mkdir(exist_ok=True)
    (d / f"{name}.json").write_text(json.dumps({"networks": networks, "paused": paused}))
    return d


def _block_file(data_dir, slug, mtime):
    data_dir.mkdir(exist_ok=True)
    path = data_dir / f"{slug}_last_block.txt"
    path.write_text("123")
    os.utime(path, (mtime, mtime))


def test_watched_networks_skips_paused_monitors(tmp_path):
    _monitor(tmp_path, "a", ["ethereum_mainnet"])
    _monitor(tmp_path, "b", ["ethereum_mainnet", "avalanche_c_chain"])
    d = _monitor(tmp_path, "c", ["base_mainnet"], paused=True)
    assert hc.watched_networks(d) == {"ethereum_mainnet", "avalanche_c_chain"}


def test_healthy_when_every_network_written_since_start_and_recently(tmp_path):
    data = tmp_path / "data"
    _block_file(data, "ethereum_mainnet", STARTED + 50)
    _block_file(data, "avalanche_c_chain", STARTED + 55)
    assert hc.check(data, {"ethereum_mainnet", "avalanche_c_chain"}, STARTED, STARTED + 60, 300) == []


def test_previous_tasks_recent_write_is_not_this_containers(tmp_path):
    # The volume outlives the container: a file the previous one wrote a minute before this
    # one started is fresh, but proves nothing about this container.
    data = tmp_path / "data"
    _block_file(data, "ethereum_mainnet", STARTED - 60)
    problems = hc.check(data, {"ethereum_mainnet"}, STARTED, STARTED + 30, 300)
    assert problems == ["ethereum_mainnet: not written since this container started"]


def test_stale_file_is_unhealthy(tmp_path):
    data = tmp_path / "data"
    _block_file(data, "ethereum_mainnet", STARTED + 10)
    problems = hc.check(data, {"ethereum_mainnet"}, STARTED, STARTED + 400, 300)
    assert problems == ["ethereum_mainnet: last written 390s ago (limit 300s)"]


def test_one_stuck_network_fails_the_check(tmp_path):
    data = tmp_path / "data"
    _block_file(data, "ethereum_mainnet", STARTED + 50)
    problems = hc.check(data, {"ethereum_mainnet", "avalanche_c_chain"}, STARTED, STARTED + 60, 300)
    assert problems == ["avalanche_c_chain: no avalanche_c_chain_last_block.txt yet"]


def test_container_start_time_reads_pid1_start_ticks(tmp_path):
    proc = tmp_path / "proc"
    (proc / "1").mkdir(parents=True)
    ticks = os.sysconf("SC_CLK_TCK")
    # Field 22 (starttime) is the 20th after the parenthesised command name,
    # which may itself contain spaces and parentheses.
    after_comm = ["S"] + ["0"] * 18 + [str(42 * ticks)] + ["0"] * 10
    (proc / "1" / "stat").write_text("1 (open (zeppelin) monitor) " + " ".join(after_comm) + "\n")
    (proc / "stat").write_text("cpu 1 2 3\nbtime 1700000000\nprocesses 9\n")
    assert hc.container_start_time(proc) == 1700000000 + 42


def test_generated_monitors_watch_networks_the_check_can_name():
    # The example configuration watches at least one network, so the check
    # never passes vacuously in an image built with it.
    from pathlib import Path

    root = Path(__file__).resolve().parents[2] / "config.generated"
    for env in ("example",):
        assert hc.watched_networks(root / env / "config" / "monitors"), env
