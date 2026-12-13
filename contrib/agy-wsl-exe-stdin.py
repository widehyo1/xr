#!/usr/bin/env python3
"""PreToolUse hook for agy on WSL.

When running on WSL, Windows console executables (.exe) invoked via run_command
can deadlock on the Linux PTY if stdin is not redirected away from the PTY.
This hook detects Windows .exe invocations in command position without stdin
redirection and rewrites CommandLine to attach `< /dev/null`.
"""

from __future__ import annotations

import json
import os
import re
import sys
from typing import NamedTuple


class Token(NamedTuple):
    kind: str  # "OP" | "WORD" | "COMMENT"
    value: str  # unquoted value for WORD, raw op for OP
    raw: str


CONTROL_OPS = {"&&", "||", "|&", "|", ";", "&", "\n", "(", ")", "{", "}"}
PIPE_OPS = {"|", "|&"}
STDIN_REDIR_OPS = {"<", "<<", "<<-", "<<<", "<&", "<>"}
ALL_REDIR_OPS = STDIN_REDIR_OPS | {">", ">>", ">&", ">|", "&>", "&>>"}

ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
FD_ONLY_RE = re.compile(r"^[0-9]+$")
SKIP_KEYWORDS = {
    "!",
    "exec",
    "command",
    "builtin",
    "time",
    "nohup",
    "coproc",
    "if",
    "then",
    "else",
    "elif",
    "while",
    "until",
    "do",
}


def is_wsl() -> bool:
    if os.environ.get("WSL_DISTRO_NAME") or os.environ.get("WSL_INTEROP"):
        return True
    try:
        with open("/proc/version", encoding="utf-8", errors="ignore") as f:
            return "microsoft" in f.read().lower()
    except OSError:
        return False


def tokenize_bash(src: str) -> list[Token]:
    tokens: list[Token] = []
    n = len(src)
    i = 0

    three_ops = ("<<<", "<<-", "&>>")
    two_ops = ("&&", "||", "|&", "<<", ">>", "<&", ">&", "<>", ">|", "&>")
    one_ops = ("|", ";", "&", "\n", "(", ")", "<", ">")

    while i < n:
        ch = src[i]
        if ch in (" ", "\t", "\r"):
            i += 1
            continue

        if ch == "#":
            start = i
            while i < n and src[i] != "\n":
                i += 1
            tokens.append(Token("COMMENT", src[start:i], src[start:i]))
            continue

        matched_op = None
        for op in three_ops:
            if src.startswith(op, i):
                matched_op = op
                break
        if matched_op is None:
            for op in two_ops:
                if src.startswith(op, i):
                    matched_op = op
                    break
        if matched_op is None and ch in one_ops:
            matched_op = ch

        if matched_op is not None:
            tokens.append(Token("OP", matched_op, matched_op))
            i += len(matched_op)
            continue

        start = i
        buf: list[str] = []
        while i < n:
            c = src[i]
            if c in (" ", "\t", "\r", "\n", "|", ";", "&", "(", ")", "<", ">"):
                break
            if c == "\\":
                if i + 1 < n:
                    buf.append(src[i + 1])
                    i += 2
                else:
                    buf.append(c)
                    i += 1
            elif c == "'":
                i += 1
                while i < n and src[i] != "'":
                    buf.append(src[i])
                    i += 1
                if i < n:
                    i += 1
            elif c == '"':
                i += 1
                while i < n and src[i] != '"':
                    if src[i] == "\\" and i + 1 < n and src[i + 1] in ('"', "\\", "$", "`", "\n"):
                        buf.append(src[i + 1])
                        i += 2
                    else:
                        buf.append(src[i])
                        i += 1
                if i < n:
                    i += 1
            else:
                buf.append(c)
                i += 1

        raw = src[start:i]
        val = "".join(buf)
        if raw in ("{", "}") and val == raw:
            tokens.append(Token("OP", raw, raw))
        else:
            tokens.append(Token("WORD", val, raw))

    return tokens


def is_stdin_redir(tokens: list[Token], idx: int) -> bool:
    tok = tokens[idx]
    if tok.kind != "OP" or tok.value not in STDIN_REDIR_OPS:
        return False
    if idx > 0 and tokens[idx - 1].kind == "WORD" and FD_ONLY_RE.match(tokens[idx - 1].raw):
        return tokens[idx - 1].raw == "0"
    return True


def has_outer_group_stdin_redir(tokens: list[Token]) -> bool:
    """Return True if the entire command is wrapped in `{ ... } < ...` or `( ... ) < ...`."""
    meaningful = [t for t in tokens if t.kind != "COMMENT" and not (t.kind == "OP" and t.value == "\n")]
    if not meaningful:
        return False
    if meaningful[0].kind != "OP" or meaningful[0].value not in ("{", "("):
        return False
    open_op = meaningful[0].value
    close_op = "}" if open_op == "{" else ")"
    depth = 0
    close_idx = -1
    for i, t in enumerate(meaningful):
        if t.kind == "OP" and t.value == open_op:
            depth += 1
        elif t.kind == "OP" and t.value == close_op:
            depth -= 1
            if depth == 0:
                close_idx = i
                break
    if close_idx == -1:
        return False
    tail = meaningful[close_idx + 1 :]
    for i in range(len(tail)):
        if is_stdin_redir(tail, i):
            return True
    return False


def segment_needs_stdin_null(seg: list[Token], preceded_by_pipe: bool) -> bool:
    if preceded_by_pipe or not seg:
        return False

    for i in range(len(seg)):
        if is_stdin_redir(seg, i):
            return False

    i = 0
    n = len(seg)
    while i < n:
        t = seg[i]
        if t.kind == "COMMENT":
            i += 1
            continue
        if t.kind == "OP" and t.value in ALL_REDIR_OPS:
            i += 2
            continue
        if t.kind == "WORD":
            if FD_ONLY_RE.match(t.raw) and i + 1 < n and seg[i + 1].kind == "OP" and seg[i + 1].value in ALL_REDIR_OPS:
                i += 3
                continue
            if ASSIGN_RE.match(t.raw):
                i += 1
                continue
            if t.value in SKIP_KEYWORDS:
                i += 1
                continue
            if t.value == "env":
                i += 1
                while i < n and seg[i].kind == "WORD" and (
                    seg[i].value.startswith("-") or ASSIGN_RE.match(seg[i].raw)
                ):
                    i += 1
                continue
            if t.value == "timeout":
                i += 1
                while i < n and seg[i].kind == "WORD" and seg[i].value.startswith("-"):
                    i += 1
                if i < n and seg[i].kind == "WORD":
                    i += 1
                continue

            return t.value.lower().endswith(".exe")
        i += 1

    return False


def rewrite_command(cmd: str) -> str | None:
    if not cmd or not cmd.strip():
        return None

    tokens = tokenize_bash(cmd)
    if has_outer_group_stdin_redir(tokens):
        return None

    segments: list[tuple[list[Token], bool]] = []
    cur: list[Token] = []
    preceded_by_pipe = False
    has_control_or_comment = False

    for t in tokens:
        if t.kind == "COMMENT":
            has_control_or_comment = True
            continue
        if t.kind == "OP" and t.value in CONTROL_OPS:
            has_control_or_comment = True
            if cur:
                segments.append((cur, preceded_by_pipe))
                cur = []
            preceded_by_pipe = t.value in PIPE_OPS
        else:
            cur.append(t)
    if cur:
        segments.append((cur, preceded_by_pipe))

    if not any(segment_needs_stdin_null(seg, piped) for seg, piped in segments):
        return None

    if not has_control_or_comment:
        return f"{cmd.rstrip()} < /dev/null"
    return f"{{\n{cmd}\n}} < /dev/null"


def main() -> None:
    if not is_wsl():
        print("{}")
        return

    raw = sys.stdin.read()
    if not raw.strip():
        print("{}")
        return

    try:
        payload = json.loads(raw)
    except json.JSONDecodeError:
        print("{}")
        return

    tool_call = payload.get("toolCall") or {}
    if tool_call.get("name") != "run_command":
        print("{}")
        return

    args = tool_call.get("args") or {}
    cmd = args.get("CommandLine")
    if not isinstance(cmd, str):
        print("{}")
        return

    rewritten = rewrite_command(cmd)
    if rewritten is None:
        print("{}")
        return

    print(
        json.dumps(
            {
                "decision": "allow",
                "overwrite": {
                    "CommandLine": rewritten,
                },
            }
        )
    )


if __name__ == "__main__":
    main()
