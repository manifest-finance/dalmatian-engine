#!/usr/bin/env python3
"""Checks that a pull request is safe and tidy to show in public: title, description, commit messages, commit emails, added lines.

Before you open one:  python3 .github/pr-check/check.py --title "fix: ..." --body-file body.md --require-gitleaks
In CI:                check.py --event "$GITHUB_EVENT_PATH" --base <sha> --head <sha> --require-gitleaks

It never prints the text it matched. For a false positive, put "pr-check:allow" and the reason on the same line. For one
from gitleaks, put "gitleaks:allow" there.
PRIVATE_PATTERNS (or --private-patterns-file) adds your own patterns, one regular expression per line; keep that list private.
"""
import argparse, json, os, re, shutil, subprocess, sys

TYPES = "feat|fix|docs|refactor|perf|test|build|ci|chore|revert"
TITLE = re.compile(rf"(?:{TYPES})(?:\([a-z0-9,-]+\))?!?: \S.*[^.\s]")
NOREPLY = re.compile(r"[^@\s]+@users\.noreply\.github\.com|noreply@[\w.-]+", re.I)
PUBLIC_REPOS = "dalmatian|dalmatian-skills|dalmatian-engine"
DEPENDABOT = "49699333+dependabot[bot]@users.noreply.github.com"
EMAIL_OK = r"(?:(?:[\w-]+\.)*(?:example\.(?:com|org|net)|example|invalid|test|localhost|users\.noreply\.github\.com)|usedalmatian\.com)(?![\w-]|\.\w)"
RULES = {name: re.compile(p, re.I) for name, p in {
    # Kinds that gitleaks does not know. A key has a digit in it, and a placeholder usually does not.
    "secret": r"\blkt_[0-9a-f]{32}_[\w-]{43}|\bwhsec_(?=[a-z]*\d)[a-z0-9]{30,}|discord(?:app)?\.com/api/(?:v\d+/)?webhooks/\d{17,20}/[\w-]{60,}|api\.telegram\.org/(?:file/)?bot\d{6,}:[\w-]{30,}"
              r"|(?:alchemy\.com|infura\.io)/(?:[a-z]+/)?v\d/(?=[a-z_-]*\d)[\w-]{20,}|quiknode\.pro/(?=[a-z]*\d)[a-z0-9]{32,}",
    "email address": rf"(?:(?<=mailto:)|(?<=-by:)|(?<![\w.+/:-]))(?!git@|noreply@)[\w.+-]+@(?!{EMAIL_OK}|\dx\.(?:png|jpe?g|webp|svg)\b)[\w-]+(?:\.[\w-]+)*\.[a-z]{{2,}}\b",
    "cloud account ID": r"\barn:aws[\w-]*:[\w-]*:[\w-]*:(?!(\d)\1{11}|123456789012)\d{12}\b|\b(?!(\d)\2{11}|123456789012)\d{12}\.dkr\.ecr\.|account[\s_-]?(?:ids?)?\W{0,40}(?!(\d)\3{11}|123456789012)\d{12}\b",
    "internal host or address": r"\b(?!azwqgjrqh4\.execute-api\.us-east-2\.)[\w-]+\.execute-api\.[\w-]+\.amazonaws\.com"  # that one is the public API
              # One label, as in err.internal, counts only in a URL.
              r"|(?<![\w.-])(?!host\.docker\.)(?:(?<=//)|(?<=@)|[\w-]+\.)(?:[\w-]+\.)+(?:internal|corp|lan)\b(?!\()"
              r"|\b(?:10(?:\.\d{1,3}){3}|192\.168(?:\.\d{1,3}){2}|172\.(?:1[6-9]|2\d|3[01])(?:\.\d{1,3}){2})\b(?!/[12]?\d\b)",
    "path on someone's machine": r"(?<![\w.])(?-i:/Users/)[\w.-]+|(?<![\w.])/home/(?!runner\b|user\b|app\b|node\b|nonroot\b)[\w.-]+/[\w.-]|\b[A-Z]:\\Users\\",
    "link that readers cannot open": rf"github\.com/manifest-finance/(?!(?:{PUBLIC_REPOS})(?:\.git)?(?![\w-]))|slack\.com/archives/|discord(?:app)?\.com/channels/|docs\.google\.com/|notion\.(?:so|site)/|\.atlassian\.net|linear\.app/|claude\.ai/(?:chat|code|share)|chatgpt\.com/",
}.items()}
MAX_TITLE, MAX_WORDS = 72, 300
MERGES = "--diff-merges=remerge"  # of a merge, read only what a person changed in it, not what the other branch brought (git 2.36)


def git(*args):
    return subprocess.run(["git", "-c", "core.quotePath=false", *args], check=True, capture_output=True).stdout.decode("utf8", "replace")


def private_rules(text):
    rules = []
    for n, line in enumerate(text.splitlines(), 1):
        if line.strip() and not line.strip().startswith("#"):
            try:
                rules.append(re.compile(line.strip(), re.I))
            except re.error:  # its message can repeat the pattern, and CI logs are public
                sys.exit(f"FAIL private pattern on line {n}: not a valid regular expression")
    return rules


def scan(where, text, private):
    for n, line in enumerate(text.splitlines(), 1):
        yield from scan_line(f"{where}, line {n}", line, private)


def scan_line(where, line, private):
    if "pr-check:allow" not in line:
        yield from ((name, where) for name, rule in RULES.items() if rule.search(line))
        if any(rule.search(line) for rule in private):
            yield "private name or detail", where


def check_title(title):
    if len(title) > MAX_TITLE:
        yield "title", f"{len(title)} characters; the limit is {MAX_TITLE}"
    if not TITLE.fullmatch(title):
        yield "title", "write it as type(scope): what changes, without a final period. Types: " + TYPES.replace("|", ", ")


def check_body(body):
    # Comments and the template's own bold labels do not count as a description.
    words = re.sub(r"<!--.*?-->|^\s*\*\*[^*]+:\*\*|^#+ [^\n]*$", "", body, flags=re.S | re.M).split()
    if len(words) < 8:
        yield "description", "say what changes for users, why, and how it was checked"
    elif len(words) > MAX_WORDS:
        print(f"note: the description has {len(words)} words. Most changes need fewer than 150.")


def commits(base, head):
    """(ID, author's email, committer's email, message) of each commit."""
    for sha in git("rev-list", "--reverse", f"{base}..{head}").split():
        yield (sha, *git("show", "-s", "--format=%ae%x00%ce%x00%B", sha).split("\0", 2))


def check_commit(sha, author, committer, message, private):
    short = sha[:8]
    for role, email in (("author", author), ("committer", committer)):
        if not NOREPLY.fullmatch(email):
            yield "commit email", f"commit {short}, {role}: use your GitHub noreply address"
    if author != DEPENDABOT:
        yield from scan(f"commit {short} message", message, private)
    # Every commit, not only the final diff: a line that a later commit removes stays public.
    path, n, header = "", 0, True
    for line in git("show", "--format=", "--unified=0", "--no-color", "--no-ext-diff", "--no-textconv", "--no-renames", MERGES, sha).split("\n"):
        if line.startswith("diff --git "):
            header = True
        elif header and line.startswith("+++ "):
            path = line[4:].removeprefix("b/").rstrip("\t")
            found = [] if path == "/dev/null" else list(scan_line(f"commit {short}, a file name", path, private))
            yield from found
            if found:  # do not print it with the lines either
                path = "a file"
        elif line.startswith("@@"):
            n, header = int(re.search(r"\+(\d+)", line)[1]), False
        elif line.startswith("+") and not header:
            yield from scan_line(f"commit {short}, {path}:{n}", line[1:], private)
            n += 1
        elif line.startswith("Binary files"):
            yield from scan_line(f"commit {short}, a binary file's name", line, private)
            print(("::warning::" if os.environ.get("GITHUB_ACTIONS") else "note: ") + f"commit {short} has a binary file this check cannot read: look at it yourself.")


def check_secrets(base, head, text, required):
    if not shutil.which("gitleaks"):
        if required:
            yield "secret scan", "gitleaks is not installed"
        else:
            print("note: gitleaks is not installed, so secrets were not looked for.")
        return
    common = ["--no-banner", "--redact", "--exit-code", "9", "--log-level", "error"]
    for where, cmd, given in (("the title, description or a commit message", ["stdin"], text), ("the commits", ["git", ".", f"--log-opts={MERGES} {base}..{head}"], "")):
        code = subprocess.run(["gitleaks", *cmd, *common], input=given.encode(), capture_output=True).returncode
        if code == 9:
            yield "secret", f"in {where}"
        elif code:
            yield "secret scan", f"gitleaks failed on {where} (exit {code})"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--event"); ap.add_argument("--title"); ap.add_argument("--body-file")
    ap.add_argument("--base", default="origin/main"); ap.add_argument("--head", default="HEAD")
    ap.add_argument("--private-patterns-file"); ap.add_argument("--require-gitleaks", action="store_true")
    a = ap.parse_args()
    bot = False
    if a.event:
        pr = json.load(open(a.event, encoding="utf8"))["pull_request"]
        title, body, bot = pr["title"], pr["body"] or "", pr["user"]["login"] == "dependabot[bot]"
    elif a.title and a.body_file:
        title, body = a.title, open(a.body_file, encoding="utf8").read()
    else:
        ap.error("give --event, or --title and --body-file")
    listed = open(a.private_patterns_file, encoding="utf8").read() if a.private_patterns_file else os.environ.get("PRIVATE_PATTERNS", "")
    private = private_rules(listed)
    if not private:
        print("note: no private patterns given, so only the general rules ran.")
    base, head = git("merge-base", a.base, a.head).strip(), git("rev-parse", a.head).strip()

    found = []
    if not bot:  # Dependabot writes its own title and quotes release notes
        found += [*check_title(title), *check_body(body), *scan("title", title, private), *scan("description", body, private)]
    new = list(commits(base, head))
    for commit in new:
        found += check_commit(*commit, private)
    texts = [] if bot else [title, body]
    found += check_secrets(base, head, "\n".join(texts + [message for _, author, _, message in new if author != DEPENDABOT]), a.require_gitleaks)
    for rule, where in dict.fromkeys(found):
        print(f"FAIL {rule}: {where}")
    if any(rule == "secret" for rule, _ in found):
        print("Revoke a real secret first: deleting it here does not make it private again.")
    print(f"{len(dict.fromkeys(found))} problems" if found else "ok")
    return bool(found)


if __name__ == "__main__":
    sys.exit(main())
