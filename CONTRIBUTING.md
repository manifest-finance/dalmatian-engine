# Contributing

For people and for coding agents. This repository is the engine behind [Dalmatian](https://usedalmatian.com), a modified OpenZeppelin Monitor. The API is in [dalmatian](https://github.com/manifest-finance/dalmatian), and the `dalmatian` command is in [dalmatian-skills](https://github.com/manifest-finance/dalmatian-skills).

**A security problem never goes in an issue or a pull request.** Report it as [SECURITY.md](SECURITY.md) says.

## Propose a change

Open an issue. Say what you did, what you expected and what happened. If the unmodified [OpenZeppelin Monitor](https://github.com/OpenZeppelin/openzeppelin-monitor) has the same problem, report it there.

Only the team can open pull requests at the moment. The rest of this page applies to every pull request.

- **One change per pull request.** Keep refactoring, formatting and dependency updates apart from changes in behavior.
- Keep the difference from upstream small. Do not reformat or rename upstream's code.
- Add or change a test when behavior changes, and describe the change in [MODIFICATIONS.md](MODIFICATIONS.md).

## Checks

You need the Rust version in [`rust-toolchain.toml`](rust-toolchain.toml).

```sh
cargo build --locked
RUST_TEST_THREADS=1 cargo test --locked
```

For a change to `scripts/healthcheck.py`, also run `python3 -m pytest tests/healthcheck`. It needs [pytest](https://docs.pytest.org), and CI does not run it.

## Title and description

Title: `type(scope): what changes`, at most 72 characters. The scope is optional. Types: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.

Description: what changes for users, why, and how you checked it, in a few short sentences. Say what you did not check.

## Everything here is public

That includes titles, descriptions, comments, branch names, commit messages, test data and screenshots, and the old versions of anything you edit or force-push. Leave out:

- tokens, keys, webhook URLs and RPC URLs that contain a key, even expired ones;
- other people's names and email addresses, and anything about who uses Dalmatian or what they monitor;
- cloud account IDs, internal hosts, and paths or session links from your machine;
- links that readers cannot open, and plans that are not announced;
- anything about a security problem that is not fixed yet.

Use made-up data, such as `dev@example.com` and account `111111111111`. Commit with your [GitHub noreply address](https://docs.github.com/en/account-and-profile/how-tos/email-preferences/setting-your-commit-email-address).

### Check it before you post it

Commit, write the description to a file outside the repository, then run this. It needs git 2.36 or later and [gitleaks](https://github.com/gitleaks/gitleaks).

```sh
python3 .github/pr-check/check.py --title "fix: ..." --body-file <file> --require-gitleaks
```

It looks for much of the list above in the title, the description, your commit messages and the lines you add, and says where it found something, not what. The "PR check" workflow runs it again, but by then the text is public. It does not read branch names, comments or binary files, and it cannot tell a customer or an unannounced plan from any other word: read for those yourself.

- **A false alarm:** put `pr-check:allow` and the reason on that line, or `gitleaks:allow` if the secret scan found it.
- **"use your GitHub noreply address":** set `git config user.email` to that address, then run `git commit --amend --reset-author --no-edit`. For more than one commit, use `git rebase origin/main --exec 'git commit --amend --reset-author --no-edit'`.

## Licence

The code is under the [GNU AGPL, version 3](LICENSE), and so is every contribution. Submit only work you have the right to submit.

Everyone who takes part follows the [Code of Conduct](CODE_OF_CONDUCT.md).
