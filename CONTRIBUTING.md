# Contributing

This is the engine behind [Dalmatian](https://usedalmatian.com), a modified version of OpenZeppelin Monitor. Report a vulnerability as [SECURITY.md](SECURITY.md) describes, never in an issue.

## What we accept

**We are not accepting pull requests from outside yet.** [Issues](https://github.com/manifest-finance/dalmatian-engine/issues) are welcome: open one to report a bug, ask a question or suggest a change. Say what you did, what you expected and what happened. Leave out secrets, RPC URLs that contain a key, and real webhook URLs.

If the same problem happens in the unmodified [OpenZeppelin Monitor](https://github.com/OpenZeppelin/openzeppelin-monitor), report it there. Its maintainers have their own contribution process.

For the `dalmatian` command or the agent skills, go to [dalmatian-skills](https://github.com/manifest-finance/dalmatian-skills). For the API, go to [dalmatian](https://github.com/manifest-finance/dalmatian).

## If you change the code for your own use

The [README](README.md#build-and-run) shows how to build and run the engine. CI runs these checks, and `--check` on the example configuration:

```sh
cargo build --locked
RUST_TEST_THREADS=1 cargo test --locked
```

The license is the [GNU AGPL, version 3](LICENSE). If you let others use your modified version over a network, you must offer them its source.

Everyone who takes part here follows the [Code of Conduct](CODE_OF_CONDUCT.md).
