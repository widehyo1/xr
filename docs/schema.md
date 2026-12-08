# 이벤트와 뷰

## spool 이벤트

`$XR_HOME/spool/YYYY-MM-DD.jsonl`(로컬 날짜)에 한 줄에 JSON 하나. 모든 이벤트에 `v`(스키마 버전, 현재 1), `type`, `ts`(UTC RFC 3339, 마이크로초)가 있다. 여러 프로세스가 동시에 써도 `flock`으로 줄이 섞이지 않는다.

| type | 필드 | 언제 |
| --- | --- | --- |
| `command` | `exec_id`, `tier`(A\|B), `tool_use_id`, `session_id`, `agent`(claude\|codex\|human), `host`, `user`, `uid`, `cwd`, `command`, `argv`(B만), `environ_sha256`, `environ_source`(hook\|process), `pid`, `pgid`(B만), `run_in_background`, `description` | 실행 시작 1회 |
| `env` | `sha256`, `environ`(마스킹된 키→값) | 처음 보는 환경일 때 1회 |
| `status` | `exec_id`, `state`, `exit_code`, `detail`, `duration_ms`(A), `background_task_id`(A) | 상태가 바뀔 때마다 |
| `script` | `sha256`, `size`, `first_path` | 처음 보는 스크립트 내용일 때 1회. 내용은 `scripts/<sha256>` |
| `exec_script` | `exec_id`, `sha256`, `path`, `interpreter`, `kind`(file\|heredoc\|inline) | 실행이 쓴 스크립트마다 |
| `log` | `exec_id`, `path`, `stream`(combined) | B단계 시작 |
| `log_stat` | `exec_id`, `path`, `exists`, `bytes`, `mtime` | `xr gc`가 로그 상태 변화를 볼 때 |

`exec_id`는 ULID(시간순 정렬 가능)다. A단계의 `tool_use_id`는 Claude Code 대화 기록의 `tool_use.id`와 같다.

### 스크립트 감지

- heredoc: `<<EOF`, `<<'EOF'`, `<<-EOF`. 인터프리터는 그 줄 마지막 명령 구간의 첫 단어.
- 파일: 인터프리터(`sh`, `bash`, `python3`, `node`, `uv run`, `ruby`, `perl`, `awk`, `jq`, `duckdb` 등) 뒤의 인자, 스크립트 확장자(`.sh`, `.py`, `.js`, `.sql`, …)를 가진 단어, 명령 구간 첫 자리의 `./x`·`/x`·`~/x` 가운데 존재하는 텍스트 파일(2MB 이하, NUL 없음).
- B단계 argv: `sh -c CODE`의 CODE(`inline`), argv[0]이 스크립트 파일인 경우.

## parquet

`xj compact`가 지난 날짜 spool을 테이블별로 나눠 `parquet/<table>/date=YYYY-MM-DD/data.parquet`에 쓴다. 물리 테이블: `exec_command`, `environ`, `exec_status`, `script`(내용 포함), `exec_script`, `log`, `log_stat`. `date=0000-00-00`은 빈 스키마 placeholder다.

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
| `exec_parent` | B단계 실행 → 그것을 띄운 A단계 Bash 호출(같은 세션, `xr run`/`run-long`을 부른 호출, 시작 시각이 그 구간 안) |

예:

```sql
-- 오늘 실패한 실행
SELECT exec_id, command, exit_code FROM execs WHERE outcome = 'failed' AND started_at >= current_date;
-- 특정 스크립트 내용이 쓰인 모든 실행
SELECT exec_id, path FROM script WHERE sha256 LIKE 'ab08%';
