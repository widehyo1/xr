# xr

에이전트(Claude Code 등)가 실행한 명령의 메타정보를 기록하고, 실행 중인 작업의 로그를 바로 볼 수 있게 하는 CLI.

- **무엇을 남기나:** 명령, 서버, 계정, cwd, 환경변수(비밀값 마스킹), 실행한 스크립트 원본, 로그 경로, 상태 이력
- **어떻게 남기나:** 날짜별 JSONL spool에 한 줄씩 덧붙인다. 데몬이 없다.
- **어떻게 보나:** `xj`(전역 justfile)와 duckdb 뷰. 지난 날짜는 parquet로 정리한다.

```
xj ps                 # 실행 중 목록
xj log                # 여기서 실행 중인 작업의 로그 끝부분 (ID를 주지 않는다)
xj grep '^=== '       # 그 로그에서 찾기
xj show               # 명령·환경·스크립트·상태 이력
xj script             # 실행했던 스크립트 원본 (원본 파일이 지워졌어도 나온다)
xj serve              # 브라우저로 보는 대시보드 (http://127.0.0.1:7878/)
```

## 두 가지 기록 경로

| 경로 | 대상 | 남는 것 | 켜는 법 |
| --- | --- | --- | --- |
| A. hook | Claude Code의 모든 Bash 호출 | 명령, cwd, 상태, `tool_use_id`, 근사 environ(hook 프로세스의 환경), 명령에서 찾은 스크립트 | `xr hooks install` |
| B. 감독 실행 | `xr run`(또는 `xr begin`/`xr end`를 부르는 다른 감독 도구)으로 띄운 작업 | A의 모든 것 + pid, 로그 파일, 실행 시점의 정확한 environ, 상한·신호 처리 결과 | `xr run -- 명령` |

A는 명령을 고치지 않는다. Bash 도구의 셸 상태(`cd` 유지 등)를 깨지 않기 위해서다. 로그 파일이 필요한 오래 걸리는 작업은 B로 실행한다.

## 설치

필수: Rust(cargo), [`just`](https://github.com/casey/just), [`duckdb`](https://duckdb.org) CLI, `jq`. 선택: `fzf`(여럿일 때 고르기), `bat`(`xj script` 강조, Debian·Ubuntu에서는 `batcat`).
macOS와 Linux에서 동작한다(macOS에서는 `xr run`이 `caffeinate`로 잠자기를 막는다).

```sh
git clone <this repo> && cd xr
just doctor    # 필요한 도구 진단. 빠졌거나 오래된 것은 설치 명령을 보여 준다
just install   # xr, xj → $CARGO_HOME/bin, justfile·SQL → $XR_HOME (기본 ~/.xr)
just hooks     # ~/.claude/settings.json에 hook 6개 등록 (백업을 남긴다). agy: just hooks agy, codex: just hooks codex, 전체: just hooks all
xj doctor      # 점검
```

`just hooks`가 등록하는 것 (`xr hooks status`로 확인, `just unhooks`로 해제):

| 이벤트 | matcher | 명령 |
| --- | --- | --- |
| PreToolUse | Bash | `xr hook pre` |
| PostToolUse | Bash | `xr hook post` |
| PostToolUseFailure | Bash | `xr hook post` |
| SessionStart | (전체) | `xr hook session-start` |
| UserPromptSubmit | (전체) | `xr hook prompt` |
| Stop | (전체) | `xr hook stop` |

hook은 오류가 나도 항상 종료 코드 0으로 끝나 세션을 막지 않는다. 오류는 `$XR_HOME/hook-errors.log`에 남는다. 호출당 추가 지연은 수 ms다.

PostToolUse hook은 성공으로 끝난 명령의 출력에 오류 문구가 있고 종료 코드가 가려졌거나(`| tail` 등) 문구가 stderr에 있으면, 그리고 zsh가 glob을 풀지 못했으면(`no matches found`) 그 사실을 에이전트 문맥에 넣는다. 조건은 `hidden_failure`와 같다. 하위 에이전트와 workflow 에이전트에게도 전달된다.

SessionStart hook은 그 디렉터리에서 아직 실행 중인 B단계 작업을 에이전트 문맥에 넣는다. `/clear`나 compact 뒤에도 에이전트가 돌던 작업을 안다.

## xr run

```sh
xr run --limit 600 -- ./long-job.sh arg
xr run --limit 3600 --log ./build.log --detail "release build" -- sh -c 'make all && make test'
```

- 로그: 기본 `$XR_HOME/logs/<exec_id>.log` (stdout+stderr). `--log`로 바꾼다. 이미 있으면 거부한다.
- `--limit SEC`: 넘으면 프로세스 그룹에 SIGTERM, `--grace`(기본 10초) 뒤 SIGKILL.
- 명령은 새 프로세스 그룹에서 돈다. 끝나면 그룹에 남은 자식도 정리한다.
- 자식에게 `XR_EXEC_ID`를 넘긴다.
- 종료 코드: 명령의 코드, 상한 124, 명령 없음 127, 신호 128+N.
- 시작할 때 stderr에 `xr: exec_id=... log=...`를 출력한다.

### 다른 감독 도구와 연동

자체 감독 스크립트가 있다면 `xr begin`과 `xr end`만 부르면 된다. [`contrib/supervisor_example.py`](contrib/supervisor_example.py)가 최소 예시다.

```sh
IFS=$'\t' read -r id log < <(xr begin --pid $$ --detail "why" -- cmd args)
cmd args > "$log" 2>&1; rc=$?
xr end "$id" --state $([ $rc -eq 0 ] && echo succeeded || echo failed) --exit-code $rc
```

`--pid`는 감독 프로세스의 pid다. 그 프로세스가 `xr end` 없이 사라지면 `xr gc`가 `lost`로 판정한다.

## xj 레시피

`xj`는 `just --justfile $XR_HOME/justfile`의 실행기다. 인자 없이 부르면 fzf로 레시피를 고른다(`just --choose`).

| 레시피 | 하는 일 |
| --- | --- |
| `xj ps [-a] [--stale] [--json]` | 실행 중 목록. `-a`는 끝나지 않은 A단계도(에이전트 열 포함), `--stale`은 Claude 프로세스가 사라진 A단계 기록도 |
| `xj here` | 여기(아래 "ID 자리" 참고)서 실행 중인 것만 |
| `xj tail [ID]` | 로그를 따라 보기(끝나지 않는다, 사람용) |
| `xj log [ID] [N]` | 로그 끝 N줄만 출력하고 끝난다(에이전트용). `xj log 200`처럼 숫자만 주면 여기 작업의 끝 200줄 |
| `xj grep '정규식' [ID]` | 로그에서 `grep -E`에 맞는 줄을 줄 번호와 함께 |
| `xj path [ID]` | 로그 파일 경로만. 예: `less "$(xj path)"` |
| `xj serve [포트]` | 실행 목록·명령·상태 이력·스크립트·로그(따라 읽기, 정규식 찾기)를 브라우저로 보는 읽기 전용 대시보드. `127.0.0.1`에만 열리고 끝나지 않는다(기본 포트 7878) |
| `xj recent [N] [A\|B]` | 최근 실행 목록 |
| `xj show [ID]` | 명령, 상태 이력, 스크립트, 로그 |
| `xj env [ID] [정규식]` | 실행 시점 환경변수 전부를 `KEY=VALUE` 줄로. 터미널이면 pager로 연다 |
| `xj script [ID]` | 스크립트 원본 |
| `xj running [N] [keep]` | 지금 실행 중인 Bash 호출(주·하위 에이전트, 백그라운드)과 출력 끝 N줄. Claude Code가 실행 중에 쓰는 출력 파일(`…/tasks/<id>.output`)을 읽으므로 hook이 필요 없다 |
| `xj keep [ID\|all]` | 실행 중인 호출의 출력을 `logs/`에 따라 쓴다(`log` 이벤트 `stream: task`). 호출이 끝나 Claude Code가 파일을 지워도 전체 출력이 남고 `xj log`로 본다. 원본 파일은 읽기만 한다(링크·이동하면 Claude Code가 그 명령을 죽인다) |
| `xj output [ID]` | A단계 실행의 출력. Claude Code 대화 기록에서 찾는다(하위 에이전트·workflow 에이전트 기록 포함) |
| `xj bg [ID\|task id] [N]` | 백그라운드 Bash(`run_in_background`)의 출력 끝 N줄 |
| `xj agents [세션\|latest]` | 세션의 하위 에이전트별 상태, 마지막 도구 호출, Bash 실행·실패 수 |
| `xj turns [N]` | 최근 작업 단위(사용자 발화 1회): 벽시계 시간, 실행 수·시간, 실패, 가려진 실패 |
| `xj fp [N] [정렬 열]` | 명령 지문별 횟수·시간(중앙값, p90)·실패 |
| `xj hidden [N]` | 성공으로 기록됐지만 오류 문구가 있는 실행 |
| `xj sql 'QUERY'` / `xj shell` | duckdb로 직접 조회 |
| `xj compact` | 지난 날짜 spool → parquet |
| `xj gc [--keep-days N]` | `lost`·`deleted` 판정, 로그 상태 갱신, N일(기본 30) 지난 로그 삭제 |
| `xj doctor` | 읽기 전용 점검 |

ID 자리에는 전체 exec_id, 앞부분, `latest`를 쓸 수 있다.
`latest`는 호출한 쪽의 범위에서 가장 늦게 시작한 B단계 실행이다. `CLAUDE_CODE_SESSION_ID`가 있으면 그 세션, 없으면 현재 디렉터리와 그 아래에서 실행된 것만 본다. 실행 중 여부는 따지지 않는다. 범위 안에 기록이 없으면 실패한다. 전체에서 고르려면 `xr log-path latest --all`을 쓴다.

### ID 자리

`tail`, `log`, `grep`, `path`, `show`, `env`, `script`의 ID는 비워 두면 `here`다.

| 값 | 고르는 것 |
|---|---|
| (비움) `here` | 여기서 실행 중인 B단계. 하나면 바로 그것, 여럿이면 터미널에서는 고르는 화면(fzf), 터미널이 아니면 후보를 보이고 종료 코드 3. 실행 중인 것이 없으면 여기서 가장 늦게 시작한 것 |
| `--choose` (`pick`) | 여기의 실행 중인 것과 최근 끝난 것에서 고른다 |
| `latest` | 여기서 가장 늦게 시작한 것(실행 중 여부와 무관) |
| exec_id 또는 앞부분 | 그 실행 |

"여기"는 호출한 세션(`CLAUDE_CODE_SESSION_ID`)이 띄운 실행이 있으면 그것, 없으면 지금 디렉터리 아래이거나 같은 git 저장소(worktree 포함)에서 띄운 실행이다. 판정은 `xr select [TARGET] [--list] [--cwd DIR]`이 한다.

`xj compact`와 `xj gc`는 자동으로 돌지 않는다. 하루 한 번 부르는 곳에 넣는다. 예:

```sh
alias startwork='... && xj compact && xj gc'
```

## 상태

| state | 의미 | 기록 주체 |
| --- | --- | --- |
| `running` | 시작됨 | hook pre / `xr begin`·`xr run` |
| `succeeded` | 종료 코드 0 | hook post / `xr end`·`xr run` |
| `exited` | 명령은 끝났으나 종료 코드를 알 수 없음 | Codex hook post |
| `failed` | 종료 코드 0 아님, 또는 실행 실패 | hook post / `xr end`·`xr run` |
| `killed` | 상한 초과, 신호, 사용자 중단 | hook post / `xr end`·`xr run` |
| `backgrounded` | Bash 도구가 백그라운드로 넘김 | hook post |
| `lost` | 감독 프로세스(또는 Claude)가 종료 기록 없이 사라짐. 추측하지 않고 이렇게 둔다 | `xr gc` |
| `deleted` | 로그 파일이 사라짐 | `xr gc` |

`exec_state_latest` 뷰의 `state`는 마지막 이벤트, `outcome`은 `deleted`를 뺀 마지막 이벤트다.

## 저장 구조

```
$XR_HOME/                    (기본 ~/.xr, 권한 700)
  justfile spool.sql views.sql
  spool/YYYY-MM-DD.jsonl     실시간 이벤트 (정리 전)
  spool/done/                정리가 끝난 spool
  parquet/<table>/date=YYYY-MM-DD/data.parquet
  scripts/<sha256>           스크립트 원본 (내용 해시로 중복 제거)
  env/<sha256>               기록한 환경의 표시 파일
  logs/<exec_id>.log         xr run 기본 로그
  run/a, run/b               실행 중 registry
```

이벤트 형식과 duckdb 뷰는 [docs/schema.md](docs/schema.md)에 있다.

## statusline 예시

Claude Code statusline 스크립트에 실행 중인 B단계 수를 붙이는 예:

```sh
n=$(xr count 2>/dev/null || echo 0)
[ "${n:-0}" -gt 0 ] && printf ' | ⚙ xr %s' "$n"
```

## 비밀값

환경변수는 키 이름이 `token`, `secret`, `passw`, `private`, `credential`, `auth`, `cookie`, `key`, `session_id`, `signature`를 포함하거나(대소문자 무시), 값이 `ghp_`, `sk-`, `xox?-`, `AKIA`, `eyJ` 등으로 시작하면 `***`로 저장한다. URL 안의 비밀번호(`://user:pw@`)도 가린다. 마스킹 전 전체 환경의 SHA-256만 비교용으로 남는다.

명령 문자열과 스크립트 원본은 가리지 않는다. 명령줄에 비밀값을 직접 쓰면 그대로 남는다. `$XR_HOME`을 백업·동기화 대상에서 빼는 것을 권한다.

## 한계

- A단계 environ은 hook 프로세스의 환경이라 실제 셸 환경과 조금 다를 수 있다(`environ_source = hook`).
- Codex의 Bash PostToolUse hook은 명령 출력을 전달하지만 종료 코드를 제공하지 않을 수 있다. 이 경우 성공·실패를 추측하지 않고 `exited`로 기록한다. 정확한 종료 상태가 필요하면 `xr run`을 사용한다.
- Bash 도구의 백그라운드 작업은 시작만 보이고 끝은 보이지 않는다(`backgrounded`). 끝까지 추적하려면 그 안에서 `xr run`을 쓴다.
- A단계 hook은 Claude Code(`--target claude`), Antigravity(`--target agy`, `~/.gemini/config/hooks.json`), Codex CLI(`--target codex`, `~/.codex/hooks.json`, `/hooks` 신뢰 승인 필요)를 지원한다. `agy`에서 B단계(`xr run`)를 샌드박스 안에서 쓰려면 `~/.gemini/antigravity-cli/settings.json`의 `permissions.allow`에 `"write_file(/home/<user>/.xr)"`를 추가한다.
- WSL의 `agy`에서 Windows `.exe`(`cmd.exe`, `powershell.exe` 등)를 `< /dev/null` 없이 실행하면 PTY 데드락으로 로그가 `0 B`에서 멈출 수 있다. 원인과 자동 부착 hook은 [docs/wsl-agy-exe.md](docs/wsl-agy-exe.md)·[contrib/agy-wsl-exe-stdin.py](contrib/agy-wsl-exe-stdin.py)를 참고한다.
- `xj running`·`xj keep`·`xj bg`·`xj agents`는 현재 Claude Code 전용이다.

## 개발

```sh
just check   # clippy + 단위·통합 테스트 (통합 테스트는 격리된 XR_HOME에서 바이너리를 실행)
just doctor  # 코드가 그대로인데 check가 실패하면: 도구 버전 진단(오래된 stable은 rustup update stable)
```

## 라이선스

MIT
