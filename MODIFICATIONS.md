# Modifications

This is a modified version of [OpenZeppelin Monitor](https://github.com/OpenZeppelin/openzeppelin-monitor),
based on v1.7.0 (commit `4565bb18198d76d651870bc701369b5f53198411`). Villcaso Corporation modified it for
[Dalmatian](https://usedalmatian.com) from 2026-06-11 to 2026-12-22 and prepared this copy on
2026-12-23. This file and
[NOTICE](NOTICE) are the notices of modification that section 5(a) of the GNU AGPL, version 3, requires.
The modified engine is version 0.11.4, commit `1923604b3d461798b2bad35a867f225e9922011a` in Dalmatian's
private deployment repository. The binary reports itself as
`1.7.0+manifest.0.11.4`: the upstream version it is based on, then the version of the modifications.

## What changed in the engine

- **Rules reload without a restart.** With `MONITOR_RELOAD_DIR` set, the engine polls
  `MONITOR_RELOAD_DIR/CURRENT` every `MONITOR_RELOAD_INTERVAL_SECS` (default 5), loads the rule
  version it names, validates it and swaps it in between blocks. A version that fails validation is
  reported, and the engine keeps running on the previous one (`src/bootstrap/reload.rs`).
- **Status file.** With `MONITOR_STATUS_FILE` set, the engine writes a JSON file every
  `MONITOR_STATUS_INTERVAL_SECS` (default 30) with the active rules version, any version that failed
  to load, and the state of each network and monitor (`src/bootstrap/status.rs`).
- **JSON logs.** `LOG_FORMAT=json` writes one JSON object per line (`src/utils/logging/json.rs`).
- **RPC credentials are removed from logged URLs** (`src/utils/logging/redact.rs`).
- **Fewer RPC requests.** Transaction receipts are fetched only for transactions that otherwise
  match. The `fetch_blocks_by_logs` network option scans logs first and fetches only the blocks that
  hold one from a monitored address.
- **RPC reliability.** A response body that fails to arrive in full is retried, and a block's logs
  are requested by block hash.
- **Missed blocks.** A block that cannot be filtered is retried instead of counted as processed,
  older blocks go to the recovery job, checkpoint files are replaced by rename, and the checkpoint
  never moves backwards.
- **Graceful stop.** After SIGTERM, running work has up to 25 seconds to finish.
- **Configuration checks.** A trigger ID that appears twice is an error.
- **Dependencies.** The unused `stellar-rpc-client` crate is removed and `Cargo.lock` is updated.
- **Container image.** `Dockerfile.production` copies in the configuration tree that `MONITOR_ENV`
  selects, the `boto3` Python package for trigger scripts, and `scripts/healthcheck.py`.

## What this copy leaves out

This copy is exported from Dalmatian's private deployment repository. The operator's own monitor definitions and their
generator, the deployment infrastructure and the CI pipelines are not included; the engine does not
need them to build or run. In the included files, comments and settings that referred to those parts
were reworded or removed, one address in a unit test was replaced, the default `MONITOR_ENV`
became `example`, the version in `Cargo.toml` and `Cargo.lock` was marked as modified, the images
create `/app/data`, and `docker-compose.yaml` builds this source instead of using upstream's image.
Apart from that version, the engine's code is the code the operator runs. Upstream's GitHub workflows
and issue templates are not included either; this repository has its own workflows and
pull request template.

The README, the contributing guide, the code of conduct's contact address and the Docker guide were
replaced or changed to describe this version. `docker-compose.yaml` runs the example configuration by
default. Upstream's list of users (`INTHEWILD.md`) and website settings (`netlify.toml`) were removed.

## Modified, added and removed files

Compared with v1.7.0. The date is the file's last change in the source repository, or, where
marked "this copy", the day it was prepared for this copy.

| File                                                                | Change   | Date                   |
| ------------------------------------------------------------------- | -------- | ---------------------- |
| `.dockerignore`                                                     | modified | 2026-12-23 (this copy) |
| `.env.example`                                                      | modified | 2026-12-23 (this copy) |
| `.gitattributes`                                                    | added    | 2026-12-23 (this copy) |
| `.github/pr-check/check.py`                                         | added    | 2026-12-23 (this copy) |
| `.github/pr-check/test.py`                                          | added    | 2026-12-23 (this copy) |
| `.github/pull_request_template.md`                                  | modified | 2026-12-23 (this copy) |
| `.github/workflows/ci.yml`                                          | added    | 2026-12-23 (this copy) |
| `.github/workflows/pr-check.yml`                                    | added    | 2026-12-23 (this copy) |
| `.typos.toml`                                                       | modified | 2026-10-20             |
| `AGENTS.md`                                                         | added    | 2026-12-23 (this copy) |
| `CHANGELOG.upstream.md`                                             | added    | 2026-12-03             |
| `CLAUDE.md`                                                         | added    | 2026-12-23 (this copy) |
| `CODE_OF_CONDUCT.md`                                                | modified | 2026-12-23 (this copy) |
| `CONTRIBUTING.md`                                                   | modified | 2026-12-23 (this copy) |
| `Cargo.lock`                                                        | modified | 2026-12-23 (this copy) |
| `Cargo.toml`                                                        | modified | 2026-12-23 (this copy) |
| `DOCKER_README.md`                                                  | modified | 2026-12-23 (this copy) |
| `Dockerfile.development`                                            | modified | 2026-12-23 (this copy) |
| `Dockerfile.production`                                             | modified | 2026-12-23 (this copy) |
| `MODIFICATIONS.md`                                                  | added    | 2026-12-23 (this copy) |
| `NOTICE`                                                            | added    | 2026-12-23 (this copy) |
| `README.md`                                                         | modified | 2026-12-23 (this copy) |
| `SECURITY.md`                                                       | modified | 2026-12-23 (this copy) |
| `config.generated/example/config/monitors/large_usdc_transfer.json` | added    | 2026-12-23 (this copy) |
| `config.generated/example/config/networks/ethereum_mainnet.json`    | added    | 2026-12-23 (this copy) |
| `config.generated/example/config/triggers/.gitkeep`                 | added    | 2026-12-23 (this copy) |
| `docker-compose.yaml`                                               | modified | 2026-12-23 (this copy) |
| `docs/index.mdx`                                                    | modified | 2026-12-08             |
| `docs/rpc.mdx`                                                      | modified | 2026-10-20             |
| `fuzz/Cargo.lock`                                                   | modified | 2026-12-22             |
| `osv-scanner.toml`                                                  | modified | 2026-12-23 (this copy) |
| `scripts/healthcheck.py`                                            | added    | 2026-12-23 (this copy) |
| `src/bootstrap/mod.rs`                                              | modified | 2026-12-23 (this copy) |
| `src/bootstrap/reload.rs`                                           | added    | 2026-12-03             |
| `src/bootstrap/status.rs`                                           | added    | 2026-12-23 (this copy) |
| `src/main.rs`                                                       | modified | 2026-12-23 (this copy) |
| `src/models/blockchain/mod.rs`                                      | modified | 2026-12-08             |
| `src/models/config/trigger_config.rs`                               | modified | 2026-12-03             |
| `src/models/core/network.rs`                                        | modified | 2026-12-08             |
| `src/services/blockchain/clients/evm/client.rs`                     | modified | 2026-12-08             |
| `src/services/blockchain/transports/http/endpoint_manager.rs`       | modified | 2026-10-20             |
| `src/services/blockwatcher/recovery.rs`                             | modified | 2026-12-08             |
| `src/services/blockwatcher/service.rs`                              | modified | 2026-12-08             |
| `src/services/blockwatcher/storage.rs`                              | modified | 2026-12-08             |
| `src/services/filter/expression/helpers.rs`                         | modified | 2026-12-03             |
| `src/services/filter/expression/mod.rs`                             | modified | 2026-12-03             |
| `src/services/filter/filters/evm/filter.rs`                         | modified | 2026-12-08             |
| `src/services/filter/mod.rs`                                        | modified | 2026-12-03             |
| `src/utils/logging/json.rs`                                         | added    | 2026-12-23 (this copy) |
| `src/utils/logging/mod.rs`                                          | modified | 2026-10-20             |
| `src/utils/logging/redact.rs`                                       | added    | 2026-12-23 (this copy) |
| `src/utils/metrics/mod.rs`                                          | modified | 2026-12-03             |
| `src/utils/tests/builders/network.rs`                               | modified | 2026-12-08             |
| `tests/healthcheck/conftest.py`                                     | added    | 2026-12-23 (this copy) |
| `tests/healthcheck/test_healthcheck.py`                             | added    | 2026-12-23 (this copy) |
| `tests/integration/blockchain/clients/evm/client.rs`                | modified | 2026-12-08             |
| `tests/integration/blockchain/transports/http/endpoint_manager.rs`  | modified | 2026-10-20             |
| `tests/integration/blockwatcher/service.rs`                         | modified | 2026-12-08             |
| `tests/integration/bootstrap/main.rs`                               | modified | 2026-12-08             |
| `tests/integration/filters/evm/filter.rs`                           | modified | 2026-12-08             |
| `tests/integration/filters/solana/filter.rs`                        | modified | 2026-12-08             |
| `.github/ISSUE_TEMPLATE/bug.yml`                                    | removed  |                        |
| `.github/ISSUE_TEMPLATE/docs.yml`                                   | removed  |                        |
| `.github/ISSUE_TEMPLATE/feature.yml`                                | removed  |                        |
| `.github/RELEASE.md`                                                | removed  |                        |
| `.github/actions/prepare/action.yml`                                | removed  |                        |
| `.github/codecov.yml`                                               | removed  |                        |
| `.github/dependabot.yml`                                            | removed  |                        |
| `.github/pr-title-checker-config.json`                              | removed  |                        |
| `.github/release-please/.config.json`                               | removed  |                        |
| `.github/release-please/manifest.json`                              | removed  |                        |
| `.github/workflows/ci.yaml`                                         | removed  |                        |
| `.github/workflows/cla.yml`                                         | removed  |                        |
| `.github/workflows/codeql.yml`                                      | removed  |                        |
| `.github/workflows/pr-title.yaml`                                   | removed  |                        |
| `.github/workflows/rc.yml`                                          | removed  |                        |
| `.github/workflows/release-bins.yml`                                | removed  |                        |
| `.github/workflows/release-docker.yml`                              | removed  |                        |
| `.github/workflows/release-docs.yml`                                | removed  |                        |
| `.github/workflows/release-please.yml`                              | removed  |                        |
| `.github/workflows/release-sbom.yml`                                | removed  |                        |
| `.github/workflows/scorecard.yml`                                   | removed  |                        |
| `.github/workflows/semgrep.yml`                                     | removed  |                        |
| `.github/workflows/test-bins.yml`                                   | removed  |                        |
| `.github/workflows/update-lock.yaml`                                | removed  |                        |
| `CHANGELOG.md`                                                      | removed  |                        |
| `CODEOWNERS`                                                        | removed  |                        |
| `INTHEWILD.md`                                                      | removed  |                        |
| `netlify.toml`                                                      | removed  |                        |
