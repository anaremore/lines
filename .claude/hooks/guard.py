"""PreToolUse guard for Lines (CLAUDE.md "Never" and tier C).

Reads the hook event as JSON on stdin. Exit 2 blocks the call (stderr reaches Claude); a JSON
"ask" decision pauses for the owner; exit 0 allows. Every part of a compound command is checked
and a deny anywhere wins over an ask. Run through `guard.sh`, which fails closed if Python is
missing or this script crashes. Pattern-based: a guardrail for honest mistakes, not a security
boundary. Tested by `test_guard.py` (CLAUDE.md gate step 8, and CI).
"""

import json
import os
import re
import subprocess
import sys

ASKS = []

TOKEN = re.compile(r"""(?:[^\s"']+|"[^"]*"|'[^']*')+""")
WRAPPERS = {"&", "(", "command", "env", "time", "exec", "nohup", "sudo", "call"}
WRITE_PROGS = {"rm", "del", "mv", "cp", "remove-item", "move-item", "copy-item", "set-content",
               "add-content", "out-file", "new-item", "tee", "rename-item", "rmdir", "rd"}
GUARD_IN_SHELL = re.compile(
    r"""(^|[\s/\\"'=])(\.claude[/\\](?!worktrees|projects)|\.github[/\\]|CLAUDE(\.local)?\.md)"""
)
SECRET = re.compile(r"\b(\w*_API_KEY|LINES_CQG_PASSWORD|RITHMIC_\w*PASS\w*)\s*=")


def deny(why):
    print(f"Blocked by .claude/hooks/guard.py: {why}. See CLAUDE.md 'Never' / tier C.", file=sys.stderr)
    sys.exit(2)


def ask(why):
    ASKS.append(why)


def finish():
    if ASKS:
        out = {
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "ask",
                "permissionDecisionReason": "; ".join(dict.fromkeys(ASKS)),
            }
        }
        print(json.dumps(out))
    sys.exit(0)


def guardrail_path(path):
    """CLAUDE.md, CLAUDE.local.md, .claude/** (not worktrees or memory) and .github/**."""
    low = path.replace("\\", "/").lower()
    # A worktree under .claude/worktrees/<name>/ is a checkout: judge the path inside it.
    low = re.sub(r"^.*?(^|/)\.claude/worktrees/[^/]+/", "/", low)
    if re.search(r"(^|/)\.claude/projects/", low):
        return False
    return bool(re.search(r"(^|/)\.claude/|(^|/)\.github/|(^|/)claude(\.local)?\.md$", low))


def native_path(p):
    """Git Bash paths (`/z/x`, `~/x`) as the native paths Python can open."""
    if not p:
        return p
    p = os.path.expanduser(p)
    m = re.match(r"^/([a-zA-Z])(/.*)?$", p)
    if os.name == "nt" and m:
        return f"{m.group(1).upper()}:{m.group(2) or '/'}"
    return p


def current_branch(cwd):
    """The checked-out branch; "" when detached; None when it can't be determined."""
    try:
        out = subprocess.run(
            ["git", "symbolic-ref", "--short", "-q", "HEAD"],
            cwd=native_path(cwd) or None, capture_output=True, text=True, timeout=5,
        )
        if out.returncode not in (0, 1):
            return None
        return out.stdout.strip()
    except Exception:
        return None


def split_parts(cmd, powershell=False):
    """The simple commands of a compound one. A continued line is joined first: a backslash ends it
    in Bash, a backtick in PowerShell (where a last `\\` is just a folder). A single `&` splits too,
    except inside quotes, in a redirect (`2>&1`, `&>`), or as PowerShell's call operator. So does
    the `)` that ends a group (`(cd x && git …) 2>&1`), but not one in an argument (`-m $(date)`)."""
    if powershell:
        cmd = re.sub(r"(?<!`)((?:``)*)`[ \t]*\r?\n", r"\1 ", cmd)
    else:
        cmd = re.sub(r"(?<!\\)((?:\\\\)*)\\\r?\n", r"\1", cmd)
    out = []
    for part in re.split(r"&&|\|\||[;|\n]", cmd):
        start, i, quote, depth = 0, 0, "", 0
        while i < len(part):
            c = part[i]
            if c == ("`" if powershell else "\\") and quote != "'":
                i += 1  # the next character is itself, not a quote, a bracket or an `&`
            elif quote:
                quote = "" if c == quote else quote
            elif c in "\"'":
                quote = c
            elif (c == "&" and part[i - 1:i] not in ("<", ">") and part[i + 1:i + 2] != ">"
                  and part[start:i].strip(" \t(")):
                out.append(part[start:i])
                start, depth = i + 1, 0
            elif c == "("and part[start:i].strip(" \t("):
                depth += 1
            elif c == ")" and depth:
                depth -= 1
            elif c == ")":
                out.append(part[start:i])
                start = i + 1
            i += 1
        out.append(part[start:])
    return [p.strip() for p in out if p.strip()]


def tokens(part):
    return [t.replace('"', "").replace("'", "") for t in TOKEN.findall(part)]


def prog_name(tok):
    return re.sub(r"\.exe$", "", re.split(r"[\\/]", tok.strip("()"))[-1].lower())


def command_of(part):
    """The program a simple command runs: env assignments and wrappers (`&`, `command`, `(`) skipped."""
    part = part.lstrip("(& \t")  # `(git …`, `&"git.exe" …`, `& (git …)`
    if part.count(")") > part.count("("):
        part = part.rstrip().removesuffix(")")
    toks = tokens(part)
    i = 0
    while i < len(toks) and (re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", toks[i]) or toks[i].lower() in WRAPPERS):
        i += 1
    if i >= len(toks):
        return "", []
    return prog_name(toks[i]), toks[i + 1:]


def short_flags(args):
    return "".join(a[1:] for a in args if re.match(r"^-[A-Za-z]+$", a))


def check_git(args, cwd, raw):
    if re.search(r"core\.hookspath", raw, re.I):
        deny("disabling git hooks")
    if re.search(r"commit\.gpgsign=false", raw, re.I):
        deny("disabling commit signing")
    i = 0
    while i < len(args) and args[i].startswith("-"):
        if args[i] == "-C" and i + 1 < len(args):
            cwd = args[i + 1]
        i += 2 if args[i] in ("-C", "-c") else 1
    sub, rest = (args[i].lower(), args[i + 1:]) if i < len(args) else ("", [])
    flags = short_flags(rest)
    joined = " ".join(rest)
    if sub == "push":
        refs = [a for a in rest if not a.startswith("-")]
        if any(re.search(r"(^|:)(refs/heads/)?main$", r) for r in refs[1:]):
            deny("pushing to main (open a PR)")
        # `git push [remote] --tags` pushes tags only (asked below), never the current branch.
        if (len(refs) <= 1 and "--tags" not in rest) or "HEAD" in refs[1:]:
            branch = current_branch(cwd)
            if branch == "main":
                deny("pushing from main (open a PR)")
            if branch is None:
                deny("pushing with no explicit branch where the current branch is unknown (name the branch)")
        if "--no-verify" in rest:
            deny("skipping push hooks")
        if re.search(r"--force(?![-\w])", joined) or "f" in flags or any(r.startswith("+") for r in refs):
            deny("force push (use --force-with-lease to your own branch)")
        if re.search(r"--(delete|mirror|prune)\b", joined) or "d" in flags or any(r.startswith(":") for r in refs):
            deny("deleting or mirroring remote refs")
        if re.search(r"--(tags|follow-tags)\b", joined) or any(
            re.search(r"(^|:)(refs/tags/)?v\d+\.\d+", r) for r in refs[1:]
        ):
            ask("pushing a release tag (release.yml builds a pre-release)")
    elif sub == "branch":
        if "D" in flags or ("d" in flags and "f" in flags) or (
            "--delete" in joined and re.search(r"--force|(^|\s)-f(\s|$)", joined)
        ):
            deny("force-deleting a branch")
    elif sub in ("tag", "update-ref"):
        if "d" in flags or "--delete" in joined:
            deny("deleting a tag or ref")
    elif sub == "clean":
        if "x" in flags.lower():
            deny("git clean -x deletes gitignored recordings")
    elif sub == "add":
        if "f" in flags or "--force" in joined:
            deny("git add -f can commit licensed data")
    elif sub in ("filter-branch", "filter-repo"):
        deny("rewriting history")
    elif sub == "reflog" and rest[:1] == ["expire"]:
        deny("expiring the reflog")
    elif sub == "commit":
        if "n" in flags or "--no-verify" in rest or "--no-gpg-sign" in rest:
            deny("skipping commit hooks or signing")
    elif sub == "apply":
        ask("applying a patch (tier C if it touches the agent rules)")
    if sub in ("checkout", "restore", "rm", "mv") and GUARD_IN_SHELL.search(joined):
        ask("changing the agent rules, guardrails or CI with git (tier C)")


# The flags of `gh pr merge` and `gh api` that take a value, and those of every gh command.
GH_VALUE_FLAGS = {"-R", "--repo", "-b", "--body", "-F", "--body-file", "-t", "--subject",
                  "-A", "--author-email", "--match-head-commit", "-f",
                  "--raw-field", "--field", "-H", "--header", "-q", "--jq", "--input", "--cache",
                  "--hostname", "--template", "-p", "--preview"}


def gh_words(args):
    """gh's words, its flags without their values, and the `--repo` and `--method` values ("" when
    none)."""
    words, flags, repo, method, i = [], [], "", "", 0
    while i < len(args):
        a = args[i]
        flag, eq, value = a.partition("=")
        if a.startswith("-R") and len(a) > 2:  # `-Rowner/repo`, `-R=owner/repo`
            repo = a[2:].lstrip("=")
        elif a.startswith("-X") and len(a) > 2:  # `-XPUT`, `-X=PUT`
            method = a[2:].lstrip("=")
        elif re.match(r"-[fF].", a):  # `-fbase=main`
            flags.append(a[:2])
        elif flag in ("-X", "--method"):
            if not eq:
                i += 1
                value = args[i] if i < len(args) else ""
            method = value
        elif flag in GH_VALUE_FLAGS:
            flags.append(flag)
            if not eq:
                i += 1
                value = args[i] if i < len(args) else ""
            if flag in ("-R", "--repo"):
                repo = value
        elif a.startswith("-"):
            flags.append(a)
        else:
            words.append(a)
        i += 1
    return words, flags, repo, method.upper()


def check_gh_api(words, flags, method, joined):
    if method == "DELETE":
        deny("DELETE through the GitHub API")
    endpoint = re.sub(r"^https?://[^/]+/|^/+", "", words[1]).split("?")[0] if len(words) > 1 else ""
    # A field or a body makes it a POST; a plain GET only asks whether a PR is merged.
    writes = method not in ("", "GET") or (
        not method and any(f in ("-f", "-F", "--field", "--raw-field", "--input") for f in flags))
    if (writes and re.search(r"/pulls/[^/]+/merge$|/merges$", endpoint)) or (
            endpoint == "graphql" and re.search(r"mergePullRequest|enablePullRequestAutoMerge", joined)):
        ask("merging through the GitHub API (use `gh pr merge <n> --merge`)")


def check_gh(args, cwd):
    words, flags, repo, method = gh_words(args)
    sub = " ".join(w.lower() for w in words[:2])
    if sub in ("repo delete", "release delete"):
        deny("deleting a repo or release")
    if sub.split(" ")[0] == "api":
        check_gh_api(words, flags, method, " ".join(args))
    if sub == "pr merge":
        if any(re.match(r"--(admin|delete-branch)\b|-[mrs]*d[mrsd]*$", f) for f in flags):
            deny("merging with --admin or deleting the branch")
        # The PR as gh takes it: a number, URL or branch; none is the current branch's.
        pr = words[2:3] + (["--repo", repo] if repo else [])
        try:
            out = subprocess.run(
                ["gh", "pr", "diff", *pr, "--name-only"],
                cwd=native_path(cwd) or None, capture_output=True, text=True, timeout=30,
            )
            files = out.stdout.splitlines() if out.returncode == 0 else None
        except Exception:
            files = None
        if files is None:
            ask("merging a PR whose changed files couldn't be listed")
        elif any(guardrail_path(f) for f in files):
            ask("merging a PR that changes the agent rules, guardrails or CI (tier C)")
    if sub in ("release create", "release edit", "release upload"):
        ask("creating or changing a GitHub release")


def check_shell(cmd, cwd, powershell=False):
    for part in split_parts(cmd, powershell):
        prog, args = command_of(part)
        if prog in ("cd", "pushd", "set-location", "sl", "chdir") and args:
            cwd = args[0]
            continue
        if SECRET.search(part):
            deny("a secret inline in a command")
        if "sim-once" in part and any(prog_name(t) == "cargo" for t in tokens(part)):
            deny("sending a Sierra order (the owner runs Sim tests)")
        if prog == "git":
            check_git(args, cwd, part)
        elif prog == "gh":
            check_gh(args, cwd)
        # Writes: a write program (or sed -i), or an output redirect that isn't 2>&1 / >&2.
        writes = prog in WRITE_PROGS or (prog == "sed" and any(a.startswith("-i") for a in args))
        target = " ".join(args) if writes else ""
        for m in re.finditer(r"(?<![0-9&])>>?\s*(?!&)(\"[^\"]*\"|'[^']*'|\S+)", part):
            target += " " + m.group(1)
        if not target:
            continue
        if re.search(r"sierra\s?chart", target, re.I):
            deny("modifying Sierra Chart files")
        # A group's redirect (`(echo …) > x`) is a part of its own: what it writes came before it.
        if "disableAllHooks" in (cmd if part.startswith(">") else part):
            deny("disabling hooks")
        if GUARD_IN_SHELL.search(target):
            ask("changing the agent rules, guardrails or CI (tier C)")
        if re.search(r"docs[/\\]decisions[/\\]", target):
            ask("changing a decision record from the shell (the owner accepts decisions)")


def check_file(inp):
    path = inp.get("file_path") or inp.get("notebook_path") or ""
    low = path.replace("\\", "/").lower()
    text = inp.get("content") or inp.get("new_string") or ""
    text += "".join(e.get("new_string", "") for e in inp.get("edits") or [])
    if low.endswith(".json") and "disableallhooks" in text.lower():
        deny("disabling hooks")
    if "/third_party/" in low:
        deny("third_party/ is a vendor submodule")
    if low.endswith("/license.md"):
        deny("LICENSE.md is owner-only")
    if re.search(r"\.(lfr|scid|depth|lseg)$", low):
        deny("market-data files are never written by agents (decision 0010)")
    if "sierrachart" in low.replace(" ", ""):
        deny("Sierra Chart files are off-limits")
    if re.search(r"/docs/decisions/\d{4}-[^/]+\.md$", low):
        if os.path.exists(path):
            with open(path, encoding="utf-8") as f:
                if re.search(r"\*\*Status:\*\*\s*Accepted", f.read()):
                    ask("editing an accepted decision (only 'Superseded by NNNN', with the owner's yes)")
        if re.search(r"Status:\*\*\s*Accepted", text):
            ask("marking a decision Accepted (the owner accepts decisions)")
    if low.endswith("cargo.toml") and re.search(r"(default|features)\s*=\s*\[[^\]]*vendor-cqg", text):
        deny("vendor-cqg must never be on by default or through a dependency")
    if guardrail_path(low):
        ask("changing the agent rules, guardrails or CI (tier C)")


def main():
    ev = json.load(sys.stdin)
    tool = ev.get("tool_name", "")
    inp = ev.get("tool_input") or {}
    if tool in ("Bash", "PowerShell"):
        check_shell(inp.get("command", ""), ev.get("cwd"), tool == "PowerShell")
    elif tool in ("Edit", "Write", "MultiEdit", "NotebookEdit"):
        check_file(inp)
    finish()


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as e:  # fail closed
        print(f"guard.py crashed ({type(e).__name__}: {e}); blocking to be safe.", file=sys.stderr)
        sys.exit(2)
