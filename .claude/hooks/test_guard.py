"""Tests for the guard hook: `python .claude/hooks/test_guard.py` (CLAUDE.md gate step 8, and CI).

Runs `guard.sh` exactly as `.claude/settings.json` does (bash), so the launcher is tested too.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import types
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
GUARD_SH = os.path.join(HERE, "guard.sh")
def find_bash():
    """Git Bash on Windows (system32 bash.exe is WSL and can't see this checkout), else PATH."""
    if os.name == "nt":
        for c in (r"C:\Program Files\Git\bin\bash.exe", r"C:\Program Files\Git\usr\bin\bash.exe"):
            if os.path.exists(c):
                return c
    return shutil.which("bash")


BASH = find_bash()


def run(tool, tool_input, cwd=None):
    ev = {"tool_name": tool, "tool_input": tool_input, "cwd": cwd or HERE}
    p = subprocess.run([BASH, GUARD_SH], input=json.dumps(ev), capture_output=True, text=True, cwd=cwd or HERE)
    if p.returncode == 2:
        return "deny"
    if p.returncode != 0:
        return f"error {p.returncode}: {p.stderr}"
    if p.stdout.strip():
        return json.loads(p.stdout)["hookSpecificOutput"]["permissionDecision"]
    return "allow"


def sh(cmd, cwd=None):
    return run("Bash", {"command": cmd}, cwd)


def edit(path, new="x"):
    return run("Edit", {"file_path": path, "old_string": "a", "new_string": new})


R = "Z:/Projects/lines/"

CASES = [
    # Pushing.
    ("git push origin main", "deny"),
    ('git push origin "main"', "deny"),
    ("git push -q origin integrate:main", "deny"),
    ("git push origin HEAD:refs/heads/main", "deny"),
    ("git push -u origin agent-workflow", "allow"),
    ("git push origin main-fixes", "allow"),
    ("git push --force origin feature", "deny"),
    ("git push -f origin feature", "deny"),
    ("git push -uf origin feature", "deny"),
    ("git push origin +feature", "deny"),
    ("git push --force-with-lease origin feature", "allow"),
    ("git push --force-with-lease --force-if-includes origin feature", "allow"),
    ("git push --force-with-lease origin main", "deny"),
    ("git push origin --delete old", "deny"),
    ("git push origin :old", "deny"),
    ("git push --mirror origin", "deny"),
    ("git push --prune origin", "deny"),
    ("git push --tags", "ask"),
    ("git push origin v0.2.0", "ask"),
    # Branches, tags, history, hooks.
    ("git branch -D old", "deny"),
    ("git branch -d -f old", "deny"),
    ("git branch -d merged", "allow"),
    ("git tag -d v0.1.0", "deny"),
    ("git update-ref -d refs/heads/x", "deny"),
    ("git clean -fdx", "deny"),
    ("git clean -fd", "allow"),
    ("git add -f recordings/x.lfr", "deny"),
    ("git add -Af", "deny"),
    ("git add -A", "allow"),
    ("git commit --no-verify -m x", "deny"),
    ("git commit -n -m x", "deny"),
    ("git -c core.hooksPath=/dev/null commit -m x", "deny"),
    ('git commit -m "push fix to main branch"', "allow"),
    ("git filter-repo --path x", "deny"),
    ("git reflog expire --expire=now --all", "deny"),
    # Compound commands: every part is checked, and a deny anywhere wins over an ask.
    ("git push -u origin feat && echo main", "allow"),
    ("cargo fmt --all --check && git push origin main", "deny"),
    ("gh release create v0.2.0 && git push origin main", "deny"),
    ("git status & git push origin main", "deny"),
    ("git status &git push origin main", "deny"),
    ("git push \\\n  origin main", "deny"),
    ("git push \\\r\n  --force origin feature", "deny"),
    ("git pu\\\nsh origin main", "deny"),
    ("echo a\\\\\ngit push origin main", "deny"),  # `\\\\` is a backslash: the line ends there
    ('git commit -m "say \\"x & git push origin main\\""', "allow"),
    ('&"git.exe" push origin main', "deny"),
    ("(& git push origin main)", "deny"),
    ("(cd repo && git push origin main)", "deny"),
    ("(git push origin main) 2>&1", "deny"),
    ("((git push origin main))", "deny"),
    ("(cd repo && git push -u origin feat) 2>&1", "allow"),
    ("git commit -m $(date) --no-verify", "deny"),
    ("echo $(echo a & git push origin main)", "deny"),
    ("(echo '{\"disableAllHooks\": true}') > .claude/settings.local.json", "deny"),
    ('git commit -m "fix (a) and (b)"', "allow"),
    ("cargo build 2>&1 && git status", "allow"),
    ("cargo build &> D:/lines-tmp/logs/b.txt", "allow"),
    ("echo x >&2", "allow"),
    ('curl "https://example.com/?a=1&git push origin main"', "allow"),
    ('git commit -m "a & git push origin main"', "allow"),
    # GitHub.
    ("gh pr merge -md 12", "deny"),
    ("gh -R anaremore/lines pr merge 12 --merge --admin", "deny"),
    ("gh --repo=anaremore/lines pr merge 12 --delete-branch", "deny"),
    ("gh -R anaremore/lines release delete v0.1.0", "deny"),
    ("gh api -X PUT repos/a/b/pulls/12/merge", "ask"),
    ("gh api repos/a/b/pulls/12/merge --method PUT -f merge_method=merge", "ask"),
    ("gh api repos/a/b/merges -f base=main -f head=x", "ask"),
    ("gh api graphql -f query='mutation { mergePullRequest(input: {}) { clientMutationId } }'", "ask"),
    ("gh api repos/a/b/pulls/12", "allow"),
    ("gh api repos/a/b/pulls/12/merge", "allow"),  # asks GitHub whether it is merged
    ("gh api -X GET repos/a/b/pulls/12/merge", "allow"),
    ("gh api -XDELETE repos/a/b/git/refs/heads/x", "deny"),
    ("gh api repos/a/b/issues/1/comments -f body='never run gh api -X DELETE'", "allow"),
    ("gh api repos/a/b/merges -f base=main -f commit_message='fix -X GET handling'", "ask"),
    ("gh api -X PUT repos/a/b/pulls/12/merge?merge_method=merge", "ask"),
    ("gh api /graphql -f query='mutation { mergePullRequest(input: {}) { clientMutationId } }'", "ask"),
    ("gh api repos/a/b/issues/1/comments -f body='see /merges or mergePullRequest'", "allow"),
    ("(cd repo && gh api -X PUT repos/a/b/pulls/12/merge)", "ask"),
    ("(cd repo && gh api repos/a/b/git/refs/heads/x -X DELETE)", "deny"),
    ("gh api -p corsair -X PUT repos/a/b/pulls/12/merge", "ask"),
    ("gh api https://api.github.com/graphql -f query='mutation { mergePullRequest(input: {}) { id } }'", "ask"),
    ("gh api repos/a/b/merges -fbase=main -fhead=x", "ask"),
    ("gh api repos/a/b/issues/1/comments -fbody=x", "allow"),
    ("gh pr merge 999999 --merge", "ask"),  # changed files can't be listed: ask
    ("gh pr merge 12 --merge --admin", "deny"),
    ("gh pr merge 12 --merge --delete-branch", "deny"),
    ("gh release delete v0.1.0", "deny"),
    ("gh api -X DELETE repos/a/b/git/refs/heads/x", "deny"),
    ("gh api --method=DELETE repos/a/b/git/refs/heads/x", "deny"),
    ("gh release create v0.2.0 --draft", "ask"),
    ("gh pr create --base main --title x --body-file b.md", "allow"),
    # Wrappers and quoting don't hide the program.
    ('LINES_SIERRA_DATA="C:/SierraChart/SierraChart - Apex/Data" cargo test -p lines-official --features sim-once', "deny"),
    ('& "C:/Users/human/.cargo/bin/cargo.exe" run -p lines-official --features sim-once', "deny"),
    ("(cargo run -p lines-official --features sim-once)", "deny"),
    ("& git push origin main", "deny"),
    ("command git push origin main", "deny"),
    ('git commit -m "guard: deny disableAllHooks"', "allow"),
    ('git commit -m "guard: block --no-verify"', "allow"),
    ("git push --no-verify origin feature", "deny"),
    # Searching for rule words is fine.
    ('rg -n -- "--no-verify" CLAUDE.md', "allow"),
    ("grep -rn sim-once crates", "allow"),
    # Trading, Sierra, secrets.
    ("cargo run -p lines-official --features sim-once", "deny"),
    ('Remove-Item "C:\\SierraChart\\Data\\x.scid"', "deny"),
    ('Set-Content "C:\\SierraChart\\Sierra.config" x', "deny"),
    ('echo x > "C:\\SierraChart\\Data\\x.txt"', "deny"),
    ('ls "C:\\SierraChart\\SierraChart - Apex\\Data"', "allow"),
    ('ls "C:\\SierraChart\\Data" > files.txt', "allow"),
    ('LINES_SIERRA_DATA="C:\\SierraChart\\SierraChart - Apex\\Data" cargo test -p lines-sierra -- --ignored 2>&1', "allow"),
    ("LEVELS" + "_API_KEY=abc cargo run", "deny"),
    ("DATABENTO" + "_API_KEY=abc cargo run", "deny"),
    # The guardrails themselves.
    ("rm .claude/hooks/guard.py", "ask"),
    ("sed -i s/deny/pass/ .claude/hooks/guard.py", "ask"),
    ("git checkout x -- .claude/settings.json", "ask"),
    ("echo x > CLAUDE.md", "ask"),
    ("sed -i s/x/y/ .github/workflows/ci.yml", "ask"),
    ("cat > .github/workflows/ci.yml", "ask"),
    ("Set-Content .github/workflows/ci.yml x", "ask"),
    ("git checkout origin/x -- .github/workflows/ci.yml", "ask"),
    ("git apply fix.patch", "ask"),
    ("sed -i s/Proposed/Accepted/ docs/decisions/0021-settings.md", "ask"),
    ("cp out.png Z:/Projects/lines/.claude/worktrees/feat/assets/x.png", "allow"),
    ("cp note.md C:/Users/human/.claude/projects/z--Projects-lines/memory/x.md", "allow"),
    ('echo \'{"disableAllHooks": true}\' > .claude/settings.local.json', "deny"),
    # Everyday commands.
    ("~/.cargo/bin/cargo.exe test --workspace --no-fail-fast", "allow"),
    ("cargo clippy --workspace --all-targets --all-features -- -D warnings", "allow"),
    ("cat .claude/hooks/guard.py", "allow"),
]

# PowerShell only: a backtick continues a line, a last backslash doesn't.
POWERSHELL = [
    ("git push `\n  origin main", "deny"),
    ("ls D:\\lines-tmp\\scratch\\\ngit push origin main", "deny"),
    ('& ("git") push origin main', "deny"),
    ('(& ("git.exe") push origin main)', "deny"),
    ("& (git push origin main)", "deny"),
    ("git commit -m foo`) --no-verify", "deny"),
    ("Write-Host foo`) git push origin main", "allow"),
    ('git commit -m "say `"x & git push --force origin feat`""', "allow"),
    ('echo "a`"" & git push origin main', "deny"),
    ("echo ``\ngit push origin main", "deny"),
    ("Copy-Item a.txt D:\\lines-tmp\\scratch\\\ncat CLAUDE.md", "allow"),
    ('Copy-Item a.txt D:\\lines-tmp\\scratch\\\nls "C:\\SierraChart\\Data"', "allow"),
]

FILES = [
    (R + "third_party/cqg-webapi/proto/x.proto", "x", "deny"),
    (R + "LICENSE.md", "x", "deny"),
    (R + "recordings/x.lfr", "x", "deny"),
    ("C:/SierraChart/SierraChart - Apex/Sierra.config", "x", "deny"),
    (R + "crates/lines-app/Cargo.toml", 'default = ["vendor-cqg"]', "deny"),
    (R + "crates/lines-app/Cargo.toml", 'lines-feed = { path = "../lines-feed", features = ["vendor-cqg"] }', "deny"),
    (R + "crates/lines-app/Cargo.toml", 'vendor-cqg = ["lines-feed/vendor-cqg"]', "allow"),
    (R + ".claude/settings.local.json", '{"disableAllHooks": true}', "deny"),
    (R + ".claude/settings.local.json", "{}", "ask"),
    (R + ".claude/settings.json", "{}", "ask"),
    (R + ".claude/hooks/guard.py", "x", "ask"),
    (R + ".claude/skills/full-send/SKILL.md", "x", "ask"),
    (R + ".claude/agents/reviewer.md", "x", "ask"),
    (R + ".claude/commands/x.md", "x", "ask"),
    (R + "CLAUDE.local.md", "x", "ask"),
    (R + ".claude/hooks/guard.py", 'if "disableAllHooks" in part:', "ask"),
    (R + ".claude/worktrees/feat/crates/lines-app/src/lib.rs", "x", "allow"),
    (R + ".claude/worktrees/feat/.claude/hooks/guard.py", "x", "ask"),
    (R + ".claude/worktrees/feat/.claude/settings.json", "{}", "ask"),
    (R + ".claude/worktrees/feat/CLAUDE.md", "x", "ask"),
    (R + ".claude/worktrees/feat/.github/workflows/ci.yml", "x", "ask"),
    (R + "CLAUDE.md", "x", "ask"),
    (R + ".github/workflows/ci.yml", "x", "ask"),
    (R + "deny.toml", "x", "allow"),
    (R + "crates/lines-app/src/chart_view.rs", "x", "allow"),
    (R + "docs/invariants.md", "x", "allow"),
    ("C:/Users/human/.claude/projects/z--Projects-lines/memory/x.md", "x", "allow"),
]


def main_branch_cases():
    """Pushing with no destination from a checkout on main."""
    with tempfile.TemporaryDirectory() as d:
        subprocess.run(["git", "init", "-q", "-b", "main", d], check=True)
        return [
            (sh("git push", d), "deny", "bare push on main"),
            (sh("git push origin HEAD", d), "deny", "push HEAD on main"),
            (sh("git push -u origin feature", d), "allow", "named branch from main checkout"),
            (sh("git push --tags", d), "ask", "tags only from a main checkout"),
            (sh("git push origin --tags", d), "ask", "tags only to a remote from a main checkout"),
            (sh("git push --follow-tags", d), "deny", "follow-tags pushes the branch too"),
            (sh(f"git -C {d} push origin HEAD"), "deny", "git -C into a checkout on main"),
            (sh(f"cd {d} && git push"), "deny", "cd into a checkout on main"),
            (sh(f"cd {bash_path(d)} && git push"), "deny", "cd with a Git Bash path"),
            (sh(f"git -C {bash_path(d)} push"), "deny", "git -C with a Git Bash path"),
            (sh(f"Set-Location {d}; git push"), "deny", "Set-Location into a checkout on main"),
            (sh("cd /no/such/dir && git push"), "deny", "unknown branch, no explicit refspec"),
            (sh("cd /no/such/dir && git push -u origin feature"), "allow", "unknown branch, named branch"),
        ]


def merge_cases():
    """`gh pr merge` checks the files of the PR it names, where it runs. gh itself is faked: only
    the PR named below, asked for from that folder, touches the agent rules."""
    sys.path.insert(0, HERE)
    import guard

    def got(cmd, want_pr, want_cwd):
        def gh(argv, cwd=None, **_):
            named = argv[3:-1] == want_pr and cwd == want_cwd
            out = ".github/workflows/ci.yml" if named else "crates/lines-app/src/lib.rs"
            return subprocess.CompletedProcess(argv, 0, stdout=out, stderr="")

        real, guard.subprocess = guard.subprocess, types.SimpleNamespace(run=gh)
        guard.ASKS.clear()
        try:
            guard.check_shell(cmd, "/start")
            return "ask" if guard.ASKS else "allow"
        except SystemExit:
            return "deny"
        finally:
            guard.subprocess = real

    repo = ["--repo", "o/r"]
    cases = [
        ("gh pr merge 12 --merge", ["12"], "/start"),
        ("gh pr merge some-branch --merge", ["some-branch"], "/start"),
        ("gh pr merge --merge", [], "/start"),
        ("gh pr merge --merge -R o/r 12", ["12", *repo], "/start"),
        ("gh -R o/r pr merge 12 --merge", ["12", *repo], "/start"),
        ("gh pr merge 12 --merge --repo=o/r", ["12", *repo], "/start"),
        ("gh pr merge --merge -b 'fix -d and --admin' 12", ["12"], "/start"),
        ("cd /elsewhere && gh pr merge --merge", [], "/elsewhere"),
    ]
    return [(got(*c), "ask", c[0]) for c in cases]


def bash_path(p):
    """C:\\x\\y -> /c/x/y (how Git Bash spells native paths)."""
    p = p.replace("\\", "/")
    return f"/{p[0].lower()}{p[2:]}" if os.name == "nt" and p[1:2] == ":" else p


def decision_cases():
    with tempfile.TemporaryDirectory() as d:
        dec = os.path.join(d, "docs", "decisions")
        os.makedirs(dec)
        accepted = os.path.join(dec, "0099-accepted.md")
        proposed = os.path.join(dec, "0098-proposed.md")
        with open(accepted, "w", encoding="utf-8") as f:
            f.write("# 0099\n\n**Status:** Accepted\n")
        with open(proposed, "w", encoding="utf-8") as f:
            f.write("# 0098\n\n**Status:** Proposed\n")
        return [
            (edit(accepted), "ask", "edit accepted (supersede marker only, with the owner's yes)"),
            (edit(proposed), "allow", "edit proposed"),
            (edit(proposed, "**Status:** Accepted"), "ask", "accept a proposal"),
            (edit(os.path.join(dec, "0100-new.md"), "**Status:** Proposed"), "allow", "new proposal"),
        ]


def main():
    if not BASH:
        print("bash not found: the guard runs through guard.sh")
        sys.exit(1)
    # Each case is its own process and touches nothing shared: a few at a time.
    with ThreadPoolExecutor(max_workers=6) as pool:
        results = list(pool.map(lambda c: (sh(c[0]), c[1], c[0]), CASES))
        results += pool.map(lambda c: (run("PowerShell", {"command": c[0]}), c[1], c[0]), POWERSHELL)
        results += pool.map(lambda c: (edit(c[0], c[1]), c[2], f"edit {c[0]} <- {c[1]}"), FILES)
    results += main_branch_cases() + decision_cases() + merge_cases()
    failed = [(label, got, want) for got, want, label in results if got != want]
    for label, got, want in failed:
        print(f"FAIL {label!r}: got {got!r}, want {want!r}")
    print(f"guard tests: {len(results) - len(failed)} passed, {len(failed)} failed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
