#!/usr/bin/env python3
"""Tests check.py on small made-up repositories. Every name, address and token below is invented. Needs git and gitleaks."""
import concurrent.futures, json, os, pathlib, random, subprocess, sys, tempfile

CHECK = pathlib.Path(__file__).resolve().parent / "check.py"
ME = "12345+sample@users.noreply.github.com"
PRIVATE = "# made up\n\\bZephyrine\\b\nquokka-ledger\n"
# Built here, so that this file holds nothing a secret scanner would report.
def made_up(n, letters="abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789"):
    return "".join(random.Random(7).choices(letters, k=n))


HEX, DIGITS = "0123456789abcdef", "123456789"
TOKEN = "gh" + "p_" + made_up(36)
SECRETS = {
    "a team token": f"lkt_{made_up(32, HEX)}_{made_up(43)}",
    "a Discord webhook": f"https://discord.com/api/webhooks/{made_up(18, DIGITS)}/{made_up(68)}",
    "an Alchemy URL": f"https://eth-mainnet.g.alchemy.com/v2/{made_up(32)}",
    "an Alchemy NFT URL": f"https://eth-mainnet.g.alchemy.com/nft/v3/{made_up(32)}/getNFTs",
    "an Infura URL": f"wss://mainnet.infura.io/ws/v3/{made_up(32, HEX)}",
    "a QuickNode URL": f"https://some-name.quiknode.pro/{made_up(40, HEX)}/",
    "a Telegram bot URL": f"https://api.telegram.org/bot{made_up(10, DIGITS)}:{made_up(35)}/sendMessage",
    "a Telegram file URL": f"https://api.telegram.org/file/bot{made_up(10, DIGITS)}:{made_up(35)}/photo.jpg",
    "a Stripe webhook secret": f"whsec_{made_up(32)}",
}
BOT = "49699333+dependabot[bot]@users.noreply.github.com"
TITLE = "fix(cli): show when the sign-in code expires"
BODY = """**What changes for users:** `login --start` now prints when the code expires.

**Why:** people ran out of time without knowing it.

**How it was checked:** `npm test` passes.
"""
TEMPLATE = "<!-- Keep it short. -->\n**What changes for users:**\n\n**Why:**\n\n**How it was checked:**\n"
GOOD = {"src/a.ts": "const to = 'dev@example.com'; // arn:aws:iam::111111111111:role/x\n++ not a header\n",
        "docs/b.md": "See https://github.com/manifest-finance/dalmatian-engine and security@usedalmatian.com.\nThe check refuses 10.0.0.8. <!-- pr-check:allow a documented example -->\n"}


def run(title=TITLE, body=BODY, commits=((GOOD, "fix: expiry", ME),), user="sample", env=None):
    with tempfile.TemporaryDirectory() as t:
        t = pathlib.Path(t); repo = t / "repo"; repo.mkdir()
        def git(*a, email=ME):
            who = {f"GIT_{r}_{k}": v for r in ("AUTHOR", "COMMITTER") for k, v in (("NAME", "sample"), ("EMAIL", email))}
            return subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", *a], cwd=repo, check=True, capture_output=True, text=True, env={**os.environ, **who}).stdout.strip()
        git("init", "-qb", "main"); (repo / "README.md").write_text("sample\n"); git("add", "-A"); git("commit", "-qm", "first"); git("switch", "-qc", "work")
        for files, message, email, *author in commits:
            if message in ("merge", "update"):  # main moved on; "merge" conflicts with src/a.ts, and the files are what the person leaves
                git("switch", "-q", "main"); (repo / "public.md").write_text(f"{TOKEN}\nsam@mailbox.alt\nZephyrine\n")  # pr-check:allow invented
                if message == "merge":
                    (repo / "src").mkdir(); (repo / "src/a.ts").write_text("theirs\n")
                git("add", "-A"); git("commit", "-qm", "theirs"); git("switch", "-q", "work")
                subprocess.run(["git", "merge", "-q", "--no-commit", "main"], cwd=repo, capture_output=True,
                               env={**os.environ, "GIT_COMMITTER_NAME": "sample", "GIT_COMMITTER_EMAIL": ME})
            for name, text in files.items():
                (repo / name).parent.mkdir(parents=True, exist_ok=True); (repo / name).write_text(text)
            git("add", "-A"); git("commit", "-qm", message, "--author", f"sample <{author[0] if author else email}>", email=email)
        (t / "event.json").write_text(json.dumps({"pull_request": {"title": title, "body": body, "user": {"login": user}}}))
        p = subprocess.run([sys.executable, str(CHECK), "--event", str(t / "event.json"), "--base", "main", "--require-gitleaks"], cwd=repo,
                           capture_output=True, text=True, env={**os.environ, "PRIVATE_PATTERNS": PRIVATE, **(env or {})})
        return p.returncode, p.stdout + p.stderr


def one(text, name="src/a.ts", message="fix: x"):
    return ({name: text}, message, ME),


# (what the case shows, the rules that must fail: none means it must pass, the pull request, text that must not be echoed)
CASES = [
    ("a clean pull request", [], {}, ""),
    ("a description with headings instead of labels", [], dict(body="## What changes\n\n`login --start` prints when the code expires.\n\n## Checked\n\n`npm test` passes."), ""),
    ("a clean Dependabot pull request, with its own title and text", [], dict(title="Bump left-pad from 1.0 to 1.1", body="Thanks someone@mailbox.alt", user="dependabot[bot]"), ""),  # pr-check:allow invented
    ("a title that does not follow the format", ["title"], dict(title="Fixed some stuff."), ""),
    ("a title that is too long", ["title"], dict(title="fix: " + "very " * 20 + "long"), ""),
    ("the template left empty", ["description"], dict(body=TEMPLATE), ""),
    ("no description", ["description"], dict(body=None), ""),
    ("a commit with a personal email", ["commit email"], dict(commits=((GOOD, "fix: x", "sam@mailbox.alt"),)), "sam@mailbox.alt"),  # pr-check:allow invented
    ("a co-author with a personal email", ["email address"], dict(commits=((GOOD, "fix: x\n\nCo-authored-by: Sam <sam@mailbox.alt>", ME),)), "sam@mailbox.alt"),  # pr-check:allow invented
    ("a token in a file", ["secret"], dict(commits=one(f"const t = '{TOKEN}';\n")), TOKEN),
    ("a token that a later commit removes", ["secret"], dict(commits=(*one(f"const t = '{TOKEN}';\n"), *one("const t = '';\n"))), TOKEN),
    ("a token in the description", ["secret"], dict(body=BODY + f"\nI used {TOKEN}\n"), TOKEN),
    ("an email address in a file", ["email address"], dict(commits=one("to: sam@mailbox.alt\n")), "sam@mailbox.alt"),  # pr-check:allow invented
    ("a cloud account ID in a file", ["cloud account ID"], dict(commits=one("arn:aws:iam::314159265358:role/x\n")), "314159265358"),  # pr-check:allow invented
    ("an internal address in a file", ["internal host or address"], dict(commits=one("host = 10.20.30.40\n")), "10.20.30.40"),  # pr-check:allow invented
    ("a path on someone's machine in the description", ["path on someone's machine"], dict(body=BODY + "\nSee /Users/sam/notes.txt\n"), "/Users/sam"),  # pr-check:allow invented
    ("a link to a private repository in a commit message", ["link that readers cannot open"], dict(commits=((GOOD, "fix: x\n\nhttps://github.com/manifest-finance/dalmatian-quokka/pull/3", ME),)), "dalmatian-quokka"),  # pr-check:allow invented
    ("a private name in the title", ["private name or detail"], dict(title="fix: the alert Zephyrine asked for"), "Zephyrine"),
    ("a private name in a file name", ["private name or detail"], dict(commits=one("x\n", "docs/quokka-ledger.md")), "quokka-ledger"),
    ("a finding inside a file with a private name", ["email address", "private name or detail"], dict(commits=one("sam@mailbox.alt\n", "docs/quokka-ledger.md")), "quokka-ledger"),  # pr-check:allow invented
    ("a token in a Dependabot pull request", ["secret"], dict(title="Bump x", user="dependabot[bot]", commits=one(f"t = '{TOKEN}'\n")), TOKEN),
    *((f"{name} in the description", ["secret"], dict(body=f"{BODY}\n{value}\n"), value) for name, value in SECRETS.items()),
    *((f"{name} in a file", ["secret"], dict(commits=one(f"x = '{value}'\n")), value) for name, value in SECRETS.items()),
    ("placeholders where a secret would be", [], dict(commits=one("lkt_<id>_<secret> https://discord.com/api/webhooks/1/tok\nhttps://eth-mainnet.g.alchemy.com/v2/YOUR_ALCHEMY_API_KEY_HERE whsec_...\n")), ""),
    *((f"an email address written as {text}", ["email address"], dict(commits=one(text + "\n")), text) for text in (
        "[write](mailto:sam@mailbox.alt)", "sam@test.mailbox.alt", "sam@example.mailbox.alt", "sam@example-mailbox.alt", "sam@test-mailbox.alt")),  # pr-check:allow invented
    ("addresses that anyone may use", [], dict(commits=one("Write to a@example.com. Or b@mail.example.org, c@host.test and git@github.com:x/y\n")), ""),
    *((f"an account ID written as {text}", ["cloud account ID"], dict(commits=one(text + "\n")), text) for text in (
        'account_id = "314159265358"', "AWS_ACCOUNT_ID=314159265358", 'aws_account_id      = "314159265358"', 'account_id          = "314159265358"', "account ID 314159265358", '"accountId": "314159265358"')),  # pr-check:allow invented
    ("a token typed while resolving a merge conflict", ["secret"], dict(commits=(*one("ours\n"), *one(f"const t = '{TOKEN}';\n", message="merge"))), TOKEN),
    ("an email address typed while resolving a merge conflict", ["email address"], dict(commits=(*one("ours\n"), *one("sam@mailbox.alt\n", message="merge"))), "sam@mailbox.alt"),  # pr-check:allow invented
    ("merging main into a branch, when main has text that the check would refuse", [], dict(commits=(*one("ours\n"), ({}, "update", ME))), ""),
    ("a token added while merging main without a conflict", ["secret"], dict(commits=(*one("ours\n"), *one(f"const t = '{TOKEN}';\n", "src/b.ts", "update"))), TOKEN),
    ("a person's commit on a Dependabot branch", ["email address", "private name or detail"], dict(title="Bump x", user="dependabot[bot]", commits=one("x\n", message="fix: x\n\nAsk Zephyrine or sam@mailbox.alt")), "Zephyrine"),  # pr-check:allow invented
    ("a token in a person's commit message on a Dependabot branch", ["secret"], dict(title="Bump x", user="dependabot[bot]", commits=one("x\n", message=f"fix: x\n\n{TOKEN}")), TOKEN),
    ("Dependabot's own commit message", [], dict(title="Bump x", user="dependabot[bot]", commits=(({"a": "x\n"}, "Bump x\n\nThanks sam@mailbox.alt", "noreply@github.com", BOT),)), ""),  # pr-check:allow invented
    ("a private name after Requested-by", ["private name or detail"], dict(commits=one("x\n", message="fix: x\n\nRequested-by: Zephyrine")), "Zephyrine"),
    ("an address without brackets after Reported-by", ["email address"], dict(commits=one("x\n", message="fix: x\n\nReported-by: sam@mailbox.alt")), "sam@mailbox.alt"),  # pr-check:allow invented
    ("an address right after Reviewed-by:", ["email address"], dict(commits=one("x\n", message="fix: x\n\nReviewed-by:sam@mailbox.alt")), "sam@mailbox.alt"),  # pr-check:allow invented
    ("a noreply co-author", [], dict(commits=one("x\n", message=f"fix: x\n\nCo-authored-by: Sam <{ME}>")), ""),
    ("API routes that look like home folders", [], dict(commits=one("GET /users/me\nhref = '/home/settings/'\n")), ""),
    ("names that look like internal hosts", [], dict(commits=one("if (err.internal) http://host.docker.internal:8000\n")), ""),
    ("network ranges", [], dict(commits=one("cidr = ['10.0.0.0/16', '192.168.0.0/24', '172.16.0.0/12']\n")), ""),
    ("file names with @2x", [], dict(commits=one("icon@2x.png hero@2x.svg\n")), ""),
    ("articles on the sites of RPC providers", [], dict(commits=one("https://www.alchemy.com/list-of-web3-rpc-providers-2025\nhttps://infura.io/blog-post-about-eip-4844-blobs\nhttps://www.quiknode.pro/getting-started-with-web3\n")), ""),
    ("the public API's address", [], dict(commits=one("https://azwqgjrqh4.execute-api.us-east-2.amazonaws.com/start.md\n")), ""),
    *((f"an internal host written as {text}", ["internal host or address"], dict(commits=one(text + "\n")), text) for text in (
        "ip-10-1-2-3.ec2.internal", "http://ledger.internal:8080", "10.1.2.3:5432", "db.prod.corp",  # pr-check:allow invented
        "postgres://user@db.internal:5432/x", "https://abc123.execute-api.us-east-2.amazonaws.com")),  # pr-check:allow invented
    *((f"a home folder written as {text}", ["path on someone's machine"], dict(commits=one(text + "\n")), text) for text in ("/home/sam/notes.txt", "file:///Users/sam/x")),  # pr-check:allow invented
    ("everything wrong at once", ["title", "description", "commit email", "secret", "email address", "cloud account ID", "private name or detail"],
     dict(title="Update", body="", commits=(({"src/a.ts": f"sam@mailbox.alt\narn:aws:iam::314159265358:role/x\nZephyrine\n{TOKEN}\n"}, "wip", "sam@mailbox.alt"),)), TOKEN),  # pr-check:allow invented
]


def judge(case):
    name, rules, pr, hidden = case
    code, out = run(**pr)
    failed = sorted({l[5:].split(":")[0] for l in out.splitlines() if l.startswith("FAIL ")})
    good = failed == sorted(rules) and code == (1 if rules else 0) and not (hidden and hidden in out)
    return good, f"{'ok  ' if good else 'BAD '} {'fails' if rules else 'passes'}: {name}" + (f"  -> {', '.join(failed)}" if failed else "") + ("" if good else f"\n{out}")


with concurrent.futures.ThreadPoolExecutor(6) as pool:
    results = list(pool.map(judge, CASES))
print("\n".join(line for _, line in results))
code, out = run(env={"PATH": "/usr/bin:/bin"})  # no gitleaks there
results.append((code == 1 and "gitleaks is not installed" in out, "")); print(("ok   " if results[-1][0] else "BAD  ") + "fails: gitleaks is missing in CI")
code, out = run(commits=one("\0", "a.bin"), env={"GITHUB_ACTIONS": "true"})
results.append((code == 0 and "\n::warning::commit" in "\n" + out, "")); print(("ok   " if results[-1][0] else "BAD  ") + "warns: a binary file")
code, out = run(env={"PRIVATE_PATTERNS": "fine\n(?P=Zephyrine)"})
results.append((code == 1 and "private pattern on line 2" in out and "Zephyrine" not in out, "")); print(("ok   " if results[-1][0] else "BAD  ") + "fails: a private pattern that is not valid, without printing it")
print(f"{sum(g for g, _ in results)} of {len(results)} as expected")
sys.exit(not all(g for g, _ in results))
