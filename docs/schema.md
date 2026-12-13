# 이벤트와 뷰

## spool 이벤트

`$XR_HOME/spool/YYYY-MM-DD.jsonl`(로컬 날짜)에 한 줄에 JSON 하나. 모든 이벤트에 `v`(스키마 버전, 현재 2), `type`, `ts`(UTC RFC 3339, 마이크로초)가 있다. 여러 프로세스가 동시에 써도 `flock`으로 줄이 섞이지 않는다.

| type | 필드 | 언제 |
| --- | --- | --- |
| `command` | `exec_id`, `tier`(A\|B), `tool_use_id`, `session_id`, `agent`(claude\|agy\|codex\|human), `host`, `user`, `uid`, `cwd`, `command`, `argv`(B만), `environ_sha256`, `environ_source`(hook\|process), `pid`, `pgid`(B만), `run_in_background`, `description`, `agent_id`(A, 하위 에이전트), `turn_seq`, `turn_id`, `cmd_fp`, `cmd_norm`, `cmd_head`, `exit_masked`, `output_path`(agy A), `transcript_path`(A) | 실행 시작 1회 |
| `env` | `sha256`, `environ`(마스킹된 키→값) | 처음 보는 환경일 때 1회 |
| `status` | `exec_id`, `state`, `exit_code`, `detail`, `duration_ms`(A), `background_task_id`(A), `stdout_bytes`·`stderr_bytes`(A의 종료), `error_class`·`error_stream`·`error_line`(A의 종료, B의 `failed` 종료는 로그 끝부분으로 분류하고 `error_stream`은 `log`) | 상태가 바뀔 때마다. B의 `state`에는 `stalled`(감독자가 진전 선언을 못 지켜 끝냄, `detail`은 `stalled <종류>`)가 더 있다 |
| `turn` | `turn_id`, `session_id`, `agent`, `turn_seq`, `phase`(start\|end), `cwd`, `prompt_chars`(start) | 사용자 발화(start), 응답 종료(end) |
| `script` | `sha256`, `size`, `first_path` | 처음 보는 스크립트 내용일 때 1회. 내용은 `scripts/<sha256>` |
| `exec_script` | `exec_id`, `sha256`, `path`, `interpreter`, `kind`(file\|heredoc\|inline) | 실행이 쓴 스크립트마다 |
| `log` | `exec_id`, `path`, `stream`(combined) | B단계 시작 |
| `log_stat` | `exec_id`, `path`, `exists`, `bytes`, `mtime` | `xr gc`가 로그 상태 변화를 볼 때 |
| `stall_suspected` | `exec_id`, `kind`(quiet\|flat), `idle_secs`, `threshold_secs`, `log`, `command` | `xr watch`가 새 줄 모양이 오래 없는 실행을 처음 볼 때(종류별 1회) |
| `stall_cleared` | `exec_id`, `detail` | 알렸던 실행이 끝났을 때 |
| `retry_reset` | `cmd_fp`, `cmd_norm`, `cwd`, `reason`, `session_id` | `xr breaker --reset`으로 같은 실패 횟수를 0으로 돌릴 때 |

B단계 `command`에는 `progress`(감독자의 진전 선언, 없거나 `none: 이유`면 `xr watch`가 본다)가 더 있다. 세 이벤트(`stall_suspected`, `stall_cleared`, `retry_reset`)는 parquet로 옮기지 않고 spool에만 남는다.

`exec_id`는 ULID(시간순 정렬 가능)다. A단계의 `tool_use_id`는 Claude Code 대화 기록의 `tool_use.id`와 같다.

### 계측

스키마 2에서 더한 필드다. 이전 이벤트에서는 모두 NULL이다.

- **작업 단위(`turn`)**: 사용자 발화 한 번이 한 단위다. `UserPromptSubmit` hook이 세션별 순번(`turn_seq`)과 `turn_id`(ULID)를 `run/turn/<session>`에 적고, 그 뒤의 실행이 같은 값을 받는다. `Stop` hook이 `phase = end`를 남긴다. 발화 내용은 저장하지 않고 글자 수만 남긴다. B단계는 `CLAUDE_CODE_SESSION_ID`로 같은 단위에 붙는다.
- **명령 지문(`cmd_fp`)**: 명령에서 heredoc 본문을 지우고, 명령 이름과 옵션은 남기고, 경로·숫자·ID·따옴표 문자열·변수를 `<path>` `<n>` `<id>` `<str>` `<var>`로 바꾼 모양(`cmd_norm`, 400자까지)의 sha256 앞 16자다. 맨 단어는 구간마다 2개까지 남기고(`git log main`) 나머지는 `<arg>`다. 같은 자리표시자가 이어지면 `<path>+`로 줄인다. `cmd_head`는 `cd`·`export` 같은 준비 명령을 건너뛴 첫 명령 이름이다.
- **종료 코드 가림(`exit_masked`)**: 마지막 명령이 파이프 뒤 단계이거나(`… | tail`), `||` 뒤이거나, 끝에 붙은 `echo`·`printf`·`true`·`:`·`date`이면 참이다. 이런 명령은 앞 단계가 실패해도 성공으로 끝난다.
- **오류 문구(`error_class`)**: A단계가 끝날 때 출력의 앞 32KB와 뒤 16KB에서 찾는다. 분류: `schema_guess`, `cli_usage`, `command_missing`, `path_missing`, `shell_syntax`, `permission`, `timeout`, `exception`, `test_fail`. `error_stream`은 문구가 나온 곳(`error`: 실패 메시지, `stderr`, `stdout`), `error_line`은 맞은 줄(200자, 토큰·URL 비밀번호 마스킹)이다. `cat`·`grep`·`sqlite3` 같은 읽기 명령의 stdout은 읽은 내용일 수 있어 도구·셸이 직접 낸 줄(`ls: …`, `zsh: …`, `Parse error …`)일 때만 잡는다. 문구 일치라 오탐이 있다.

### 스크립트 감지

- heredoc: `<<EOF`, `<<'EOF'`, `<<-EOF`. 인터프리터는 그 줄 마지막 명령 구간의 첫 단어.
- 파일: 인터프리터(`sh`, `bash`, `python3`, `node`, `uv run`, `ruby`, `perl`, `awk`, `jq`, `duckdb` 등) 뒤의 인자, 스크립트 확장자(`.sh`, `.py`, `.js`, `.sql`, …)를 가진 단어, 명령 구간 첫 자리의 `./x`·`/x`·`~/x` 가운데 존재하는 텍스트 파일(2MB 이하, NUL 없음).
- B단계 argv: `sh -c CODE`의 CODE(`inline`), argv[0]이 스크립트 파일인 경우.

## parquet

`xj compact`가 지난 날짜 spool을 테이블별로 나눠 `parquet/<table>/date=YYYY-MM-DD/data.parquet`에 쓴다. 물리 테이블: `exec_command`, `environ`, `exec_status`, `script`(내용 포함), `exec_script`, `log`, `log_stat`, `turn`. `date=0000-00-00`은 빈 스키마 placeholder다.

## duckdb 뷰

`xj sql`, `xj shell`에서 쓸 수 있다. 모두 parquet ∪ 정리 전 spool이다.

| 뷰 | 내용 |
| --- | --- |
| `exec_command` | 실행 1건당 1행 + `environ`(MAP) |
| `exec_status` | 상태 이벤트(`exec_id`, `ts`, `state`, `exit_code`, `detail`, …) |
| `exec_state_latest` | 실행별 `state`(마지막), `outcome`(deleted 제외 마지막), `exit_code`, `first_at`, `last_at` |
| `script` | 실행별 스크립트(`path`, `interpreter`, `kind`, `sha256`, `size`, `content`) |
| `log` | 실행별 로그(`path`, `stream`, 최신 `exists`·`bytes`·`mtime`) |
| `execs` | 목록용 요약(`exec_id`, `tier`, `started_at`, `state`, `outcome`, `exit_code`, `took`, `cwd`, `command`, `log_path`) |
| `exec_metrics` | 실행 1건의 계측: `ms`, `stdout_bytes`, `error_class`, `cmd_fp`, `turn_id`, `hidden_failure`(성공으로 끝났지만 오류 문구가 있고, 종료 코드가 가려졌거나 문구가 stderr에 있던 실행) |
| `turns` | 작업 단위별 `wall_s`, `execs`, `exec_s`, `failed`, `hidden_failures`, `stdout_bytes` |
| `fp_stats` | 명령 지문별 `n`, `total_s`, `p50_s`, `p90_s`, `failed`, `hidden_failures`, `masked` |
| `exec_parent` | B단계 실행 → 그것을 띄운 A단계 Bash 호출(같은 세션, `xr run`/`run-long`을 부른 호출, 시작 시각이 그 구간 안) |

예:

```sql
-- 오늘 실패한 실행
SELECT exec_id, command, exit_code FROM execs WHERE outcome = 'failed' AND started_at >= current_date;
-- 특정 스크립트 내용이 쓰인 모든 실행
SELECT exec_id, path FROM script WHERE sha256 LIKE 'ab08%';

## 정체 감시와 같은 실패 차단

| 명령 | 하는 일 | 상태 |
| --- | --- | --- |
| `xr watch --once` | 실행 중인 B단계의 로그 끝 64KB를 줄 모양(시각·숫자·ID를 `#`로 가린 줄)으로 바꿔, 새 모양이 `--threshold`초(기본 600) 동안 없으면 `stall_suspected`를 남기고 macOS 알림을 띄운다. 실행을 끝내지 않는다. 진전 선언이 있는 실행은 건너뛴다 | `run/watch.json`: `heartbeat_at`, 실행별 `shapes`(모양 hash), `last_new_at`, `last_output_at`, `bytes`, `alerted` |
| `xr breaker -- ARGV` | 같은 디렉터리·같은 `cmd_fp`의 B단계가 최근 24시간에 같은 실패 서명으로 연속 3회, 또는 성공 없이 6회 끝났는지 본다. 성공과 `retry_reset`은 횟수를 0으로 돌린다 | spool의 `command`·`status`·`retry_reset` |
| `xr stalls --days N` | 끝난 B단계 로그에서 같은 줄 모양이 가장 길게 이어진 구간(줄 수와, 줄 앞 `HH:MM:SS`의 차이) | 없음(로그를 다시 읽는다) |

실패 서명은 `stalled:<종류>`, `timeout`(종료 코드 124), `positive_control`, `error_class`, `exit:<코드>` 순으로 정한다. 신호로 끝난 실행과 `lost`는 세지 않는다. 줄 모양 규칙은 `~/session-tools/run-long`의 `shape()`와 같아야 한다. 주기 실행은 `just watch-install`이 launchd(`io.xr.watch`, 60초)에 등록한다. 세션 시작 hook은 `run/watch.json`을 읽어 5분 넘게 새 모양이 없는 실행과, 5분 넘게 돌지 않은 검사기를 알린다.
