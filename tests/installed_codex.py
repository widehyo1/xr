#!/usr/bin/env python3
"""Check an installed xr using XR_HOME, CODEX_HOME and CARGO_INSTALL_ROOT."""
import json
import os
from pathlib import Path
import subprocess
import uuid

home = Path(os.environ["XR_HOME"])
binary = Path(os.environ["CARGO_INSTALL_ROOT"]) / "bin" / "xr"
config = Path(os.environ["CODEX_HOME"]) / "hooks.json"
doc = json.loads(config.read_text())
for event, phase in (("PreToolUse", "pre"), ("PostToolUse", "post")):
    entries = doc["hooks"][event]
    handlers = [h for e in entries if e.get("matcher") == "Bash" for h in e["hooks"]]
    assert any(h.get("command") == f"{binary} hook {phase} --agent codex" for h in handlers)
for name in ("justfile", "views.sql", "spool.sql"):
    assert (home / name).is_file(), name
test_id = str(uuid.uuid4())
for phase, payload in (
    ("pre", {"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": test_id, "session_id": test_id, "cwd": "/tmp", "tool_input": {"command": "exit 3"}}),
    ("post", {"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_use_id": test_id, "session_id": test_id, "tool_input": {"command": "exit 3"}, "tool_response": "Process exited with code 3\nFinal output:\n"}),
):
    subprocess.run([str(binary), "hook", phase, "--agent", "codex"], input=json.dumps(payload), text=True, check=True)
events = [json.loads(line) for p in (home / "spool").glob("*.jsonl") for line in p.read_text().splitlines()]
cmd = next(e for e in events if e.get("tool_use_id") == test_id and e["type"] == "command")
assert cmd["agent"] == "codex"
assert any(e.get("exec_id") == cmd["exec_id"] and e.get("state") == "exited" and e.get("exit_code") is None for e in events)
print("installed Codex hook records completion without inventing an exit code")
