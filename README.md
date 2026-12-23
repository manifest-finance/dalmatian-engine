# Dalmatian Engine

The engine behind [Dalmatian](https://usedalmatian.com). It watches blockchains block by block, checks each transaction, function call and event against rules you write, and runs a trigger (Slack, Discord, Telegram, email, a webhook or a script) when one matches. It supports EVM networks, Stellar and Solana, and Midnight in part.

It is a modified version of [OpenZeppelin Monitor](https://github.com/OpenZeppelin/openzeppelin-monitor) v1.7.0, published and maintained by Villcaso Corporation, the company behind Dalmatian. Most of the code is the work of OpenZeppelin and its contributors. OpenZeppelin does not publish, endorse or support this version.

[![CI](https://github.com/manifest-finance/dalmatian-engine/actions/workflows/ci.yml/badge.svg)](https://github.com/manifest-finance/dalmatian-engine/actions/workflows/ci.yml)

## Why it is modified

Dalmatian changes its rules often and has to know whether each one is running. So this version loads new rules without a restart, and writes a status file that says which rules, networks and monitors are active. It also makes fewer RPC requests, retries blocks it could not process instead of counting them as done, finishes running work before it stops, and keeps RPC credentials out of its logs. [MODIFICATIONS.md](MODIFICATIONS.md) lists every change and every changed file.

## Related repositories

| Repository                                                                   | What it is                                    | License               |
| ---------------------------------------------------------------------------- | --------------------------------------------- | --------------------- |
| [dalmatian](https://github.com/manifest-finance/dalmatian)                   | Dalmatian's API, a separate program           | PolyForm Shield 1.0.0 |
| [dalmatian-skills](https://github.com/manifest-finance/dalmatian-skills)     | The `dalmatian` command and the agent skills  | PolyForm Shield 1.0.0 |
| [openzeppelin-monitor](https://github.com/OpenZeppelin/openzeppelin-monitor) | The original software this engine is based on | AGPL-3.0              |

In the hosted service, users write monitors in a `dalmatian.yaml` file. The API compiles them into the version directories and the `CURRENT` file that this engine reads (see [Rule reload](#rule-reload)).

You do not need this repository to use the hosted service. Start at [usedalmatian.com](https://usedalmatian.com) instead.

## Build and run

The example configuration in [`config.generated/example/config/`](config.generated/example/config/) watches Ethereum mainnet for USDC transfers above 10 million USDC. It has no trigger, so it sends nothing. You need an Ethereum mainnet RPC URL.

### With Docker Compose

```sh
git clone https://github.com/manifest-finance/dalmatian-engine
cd dalmatian-engine
cp .env.example .env     # then set ETH_RPC_URL in .env
docker compose up
```

The first run builds the image from this source, which takes a while. Block checkpoints are kept in `./data`.

To use your own configuration, put it in a directory with `monitors/`, `networks/` and `triggers/` inside, and set `MONITOR_CONFIG_DIR` in `.env` to that directory, for example `MONITOR_CONFIG_DIR=./config`. There are more samples in [`examples/config/`](examples/config/).

### With Cargo

You need [rustup](https://rustup.rs), which installs the Rust version pinned in [`rust-toolchain.toml`](rust-toolchain.toml). Newer Rust versions may fail to compile a dependency. On Debian or Ubuntu, [`scripts/linux/sys_pkgs_core.sh`](scripts/linux/sys_pkgs_core.sh) installs the system packages.

The engine reads `./config` and `./.env` from the directory it runs in.

```sh
cp -R config.generated/example/config/. config/
cp .env.example .env              # then set ETH_RPC_URL in .env
cargo build --locked
./target/debug/openzeppelin-monitor --check   # checks the configuration and exits
./target/debug/openzeppelin-monitor
```

`--check` logs `Configuration validation completed successfully!` when the configuration is valid. Read the log rather than the exit status, which is 0 either way.

The binary keeps upstream's name, and `--help` lists its options. To run the tests:

```sh
RUST_TEST_THREADS=1 cargo test --locked
```

### Production image

`Dockerfile.production` copies the configuration into the image:

```sh
docker build -f Dockerfile.production -t dalmatian-engine .
docker run -e ETH_RPC_URL=<your RPC URL> -v engine-data:/app/data dalmatian-engine
```

The `/app/data` volume holds the block checkpoints. Without it, a new container starts from the latest block and misses the blocks in between. To build in your own configuration, add it as `config.generated/<name>/config/` and pass `--build-arg MONITOR_ENV=<name>`.

## Differences in use

Monitor, network and trigger files work as they do upstream, so upstream's [user documentation](https://docs.openzeppelin.com/monitor) applies. Both features below are off until you set their variable.

### Rule reload

| Variable                       | Default | Meaning                                                       |
| ------------------------------ | ------- | ------------------------------------------------------------- |
| `MONITOR_RELOAD_DIR`           | not set | The directory to load rules from. Setting it turns reload on. |
| `MONITOR_RELOAD_INTERVAL_SECS` | `5`     | How often to check for a new version, in seconds.             |

The directory holds one subdirectory per rule version, and a file named `CURRENT` that contains the name of the version to run:

```text
$MONITOR_RELOAD_DIR/
├── CURRENT          # contains: v2
├── v1/
│   ├── monitors/
│   └── triggers/
└── v2/
    ├── monitors/
    └── triggers/
```

To publish a version:

1. Write the whole version directory. Its name cannot start with a dot or contain a slash.
2. Replace `CURRENT` in one step: write a temporary file next to it, then rename it over `CURRENT`.
3. Do not change a version directory after `CURRENT` has named it. Publish a new version instead.

The engine starts on the rules in its configuration directory, then switches to the version `CURRENT` names. A block in progress finishes on the rules it started with. A version that fails validation is logged and retried, at most a minute apart, while the engine keeps running on the previous rules.

Networks are not part of a version. The engine watches the networks its startup monitors use, or every configured network if it starts with no active monitor. A version that needs any other network is rejected until you restart the engine with it. The same applies to Solana addresses that the startup monitors do not list. The notes at the top of [`src/bootstrap/reload.rs`](src/bootstrap/reload.rs) have the details.

### Status file

| Variable                       | Default | Meaning                                                           |
| ------------------------------ | ------- | ----------------------------------------------------------------- |
| `MONITOR_STATUS_FILE`          | not set | The JSON file to write. Its directory must exist and be writable. |
| `MONITOR_STATUS_INTERVAL_SECS` | `30`    | How often to write it, in seconds.                                |

The engine also writes the file right after a rule version loads or fails. Each write replaces the whole file, so a reader never sees half of one.

```json
{
  "schema": 1,
  "written_at": "2026-12-03T18:42:53Z",
  "started_at": "2026-12-03T18:00:10Z",
  "engine_version": "1.7.0+manifest.0.11.4",
  "rules": {
    "active": { "version": "v2", "activated_at": "2026-12-03T18:30:05Z" },
    "failing": null
  },
  "networks": {
    "ethereum_mainnet": {
      "state": "watching",
      "last_block": 21000000,
      "last_block_at": "2026-12-03T18:42:41Z"
    }
  },
  "monitors": [
    {
      "name": "Large USDC Transfer",
      "networks": ["ethereum_mainnet"],
      "state": "active",
      "last_match_at": null
    }
  ]
}
```

- `rules.active.version` is `boot` until a version from the reload directory loads. `rules.failing` describes a version that did not load, with its error and next retry time.
- A network or monitor that is not running has the state `not_running` and a `reason`.
- To detect a stopped engine, compare `written_at` with your own clock.

### Logs

`LOG_FORMAT=json` writes one JSON object per line instead of text.

## Upstream's documentation

The [`docs/`](docs/) directory is OpenZeppelin's documentation, not ours. Its versioned directories stop at 1.3.x, its contribution pages describe upstream's process, and it does not cover the differences above. [CHANGELOG.upstream.md](CHANGELOG.upstream.md) is upstream's release history. `setup_and_run.sh` is upstream's setup script, and it uses upstream's sample configurations.

## Which version the hosted service runs

The hosted Dalmatian service runs the engine code of version 0.11.4, the version in this repository. The hosted binary reports a different version number; otherwise the two behave the same. Releases are not tagged yet. When they are, the tag will identify the version the service runs.

## License

The [GNU Affero General Public License, version 3](LICENSE), the same as upstream. If you modify the engine and let others use it over a network, you must offer those users the source of your version (section 13). [NOTICE](NOTICE) has the copyright and attribution notices.

The Dalmatian API is a separate program under its own license.

## Questions, bugs and security

[Open an issue](https://github.com/manifest-finance/dalmatian-engine/issues) for a question or a bug. We do not accept outside pull requests yet; see [CONTRIBUTING.md](CONTRIBUTING.md). Report a vulnerability as [SECURITY.md](SECURITY.md) describes, never in an issue.
