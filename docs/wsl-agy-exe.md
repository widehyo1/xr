# WSL `agy`에서 Windows `.exe` 실행 시 로그가 0 B로 멈추는 문제

## 증상

WSL에서 `agy`를 실행하고 `xj serve-bg`로 백그라운드 작업을 볼 때, `cmd.exe`·`powershell.exe` 등 Windows 콘솔 `.exe`를 실행한 작업의 로그 파일(`~/.gemini/antigravity-cli/brain/<conv>/.system_generated/tasks/task-<idx>.log`)이 `0 B`인 채 진행 상황이 전혀 나타나지 않는다.

`xr`이 Windows `.exe`를 못 잡는 것은 아니다. `xr`은 `agy`의 `run_command` hook과 `task-<idx>.log` 파일을 그대로 읽으므로, 출력만 나오면 대시보드에 정상 표시된다.

## 원인

- `agy`의 `run_command`는 명령을 Linux PTY(`/dev/pts/N`)에 연결해 실행한다.
- WSL interop(`/init`)으로 Windows 콘솔 프로그램(`cmd.exe`, `powershell.exe` 등)을 **stdin 리다이렉션 없이** 실행하면, Windows ConPTY / 콘솔 핸들 초기화 과정에서 PTY 측 응답을 기다리며 영구 대기(deadlock)에 빠진다.
- 이 상태에서는 Windows 측 `.exe`가 CPU `0`으로 초기화 직후 멈춰 하위 프로세스(`npm`, `tsc` 등)를 실행하지 못하고, 출력도 1바이트도 나오지 않아 로그 파일이 `0 B`로 남는다.
- WSL에서 `agy`를 PowerShell로 옮겨 띄울 필요는 없다(`xr`은 macOS/Linux용). 표준입력을 PTY에서 분리(`< /dev/null`)하기만 하면 즉시 정상 출력·종료된다.

```sh
# 멈춤 (0 B)
cmd.exe /c npm run typecheck

# 정상 실행·출력
cmd.exe /c npm run typecheck < /dev/null
```

## `PreToolUse` hook으로 자동 부착하기

[`contrib/agy-wsl-exe-stdin.py`](../contrib/agy-wsl-exe-stdin.py)를 `agy`의 `PreToolUse` hook으로 등록하면, WSL에서 `run_command`가 Windows `.exe`를 실행할 때 `overwrite.CommandLine`으로 `< /dev/null`을 자동 부착한다.

### 설치

```sh
mkdir -p ~/.gemini/config/hooks
cp contrib/agy-wsl-exe-stdin.py ~/.gemini/config/hooks/wsl-exe-stdin.py
chmod +x ~/.gemini/config/hooks/wsl-exe-stdin.py
```

`~/.gemini/config/hooks.json`에 `"wsl-exe-stdin"` 블록을 추가한다(`"xr"` 블록과 병존 가능):

```json
{
  "wsl-exe-stdin": {
    "PreToolUse": [
      {
        "matcher": "run_command",
        "hooks": [
          {
            "type": "command",
            "command": "python3 ~/.gemini/config/hooks/wsl-exe-stdin.py",
            "timeout": 5
          }
        ]
      }
    ]
  }
}
```

변경은 새 `agy` 세션부터 적용된다.

### 판별 조건

- **WSL 환경**: `WSL_DISTRO_NAME` / `WSL_INTEROP` 또는 `/proc/version`의 `microsoft`가 있을 때만 동작한다.
- **명령 위치의 `.exe`**: 환경변수 대입(`FOO=bar`), 래퍼(`env`, `timeout`, `exec` 등)를 건너뛴 실행 명령어가 `.exe`(대소문자 무관)로 끝날 때만 대상이다. `grep "cmd.exe"`, `ls .../cmd.exe`, `which cmd.exe`처럼 인자로만 나오는 경우는 건드리지 않는다.
- **stdin 미분리**: 이미 `< /dev/null`, `< file`, `<<`, `<<<`, `0<` 등이 있거나 파이프 뒤(`echo hi | clip.exe`)에 있으면 건드리지 않는다.
- **재작성 형태**:
  - 단일 명령: `cmd.exe /c npm run typecheck` → `cmd.exe /c npm run typecheck < /dev/null`
  - 복합·파이프라인 명령: `{\n<원본 명령>\n} < /dev/null`
