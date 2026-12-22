# Dalmatian Engine in Docker

The engine behind [Dalmatian](https://usedalmatian.com), a modified version of [OpenZeppelin Monitor](https://github.com/OpenZeppelin/openzeppelin-monitor). We do not publish an image, so build it from this source. OpenZeppelin's published images do not contain our changes.

## Run the example

You need Docker with Compose, and an Ethereum mainnet RPC URL.

```sh
cp .env.example .env     # then set ETH_RPC_URL in .env
docker compose up -d
docker compose logs -f monitor
docker compose down
```

`./data` keeps the block checkpoints between runs. Set `MONITOR_CONFIG_DIR` in `.env` to use your own configuration directory instead of the example.

If you set `METRICS_ENABLED=true` in `.env`, start Prometheus and Grafana as well with `docker compose --profile metrics up -d`.

The [README](README.md#build-and-run) covers the production image and the engine's settings.

## Help

- Questions and bugs: [open an issue](https://github.com/manifest-finance/dalmatian-engine/issues).
- Vulnerabilities: follow [SECURITY.md](SECURITY.md), and do not open an issue.

## License

The [GNU Affero General Public License, version 3](LICENSE).
