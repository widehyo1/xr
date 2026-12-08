#!/usr/bin/env python3
"""자체 감독 스크립트를 xr과 연동하는 최소 예시.

xr begin으로 시작을 기록하고(로그 경로를 받는다), 명령을 그 로그로 실행한 뒤,
xr end로 결과를 기록한다. xr이 없거나 기록이 실패해도 명령은 그대로 실행한다.

사용: supervisor_example.py COMMAND [ARG...]
"""
import os
import shutil
import subprocess
import sys
import tempfile


def xr_begin(command, detail):
    xr = shutil.which("xr")
    if not xr:
        return None, None
    try:
        out = subprocess.run([xr, "begin", "--pid", str(os.getpid()), "--detail", detail, "--", *command],
                             capture_output=True, text=True, timeout=10, check=True)
        exec_id, log = out.stdout.strip().split("\t", 1)
        return exec_id, log
    except (OSError, ValueError, subprocess.SubprocessError):
        return None, None


def xr_end(exec_id, code, detail):
    if exec_id:
        state = "succeeded" if code == 0 else "killed" if code == 124 or code > 128 else "failed"
        subprocess.run(["xr", "end", exec_id, "--state", state, "--exit-code", str(code), "--detail", detail],
                       capture_output=True, timeout=10)


def main():
    command = sys.argv[1:]
    if not command:
        sys.exit(__doc__)
    exec_id, log = xr_begin(command, "supervisor_example")
    if log is None:
        fd, log = tempfile.mkstemp(suffix=".log")
        os.close(fd)
    print(f"log={log} exec_id={exec_id}", file=sys.stderr)
    env = dict(os.environ, XR_EXEC_ID=exec_id or "")
    with open(log, "ab") as out:
        code = subprocess.run(command, stdout=out, stderr=out, stdin=subprocess.DEVNULL, env=env).returncode
    code = code if code >= 0 else 128 - code
    xr_end(exec_id, code, "exited")
    sys.exit(code)


if __name__ == "__main__":
    main()
