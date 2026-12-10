-- spool.sql 다음에 .read 한다 (parquet placeholder가 있어야 바인딩된다)
-- parquet ∪ spool
CREATE OR REPLACE TEMP VIEW all_exec_command AS
SELECT * FROM read_parquet('parquet/exec_command/*/*.parquet', hive_partitioning = false, union_by_name = true)
UNION ALL BY NAME SELECT * EXCLUDE (filename) FROM spool_exec_command;
CREATE OR REPLACE TEMP VIEW all_environ AS
SELECT * FROM read_parquet('parquet/environ/*/*.parquet', hive_partitioning = false, union_by_name = true)
UNION ALL BY NAME SELECT * EXCLUDE (filename) FROM spool_environ;
CREATE OR REPLACE TEMP VIEW exec_status AS
SELECT * FROM read_parquet('parquet/exec_status/*/*.parquet', hive_partitioning = false, union_by_name = true)
UNION ALL BY NAME SELECT * EXCLUDE (filename) FROM spool_exec_status;
CREATE OR REPLACE TEMP VIEW all_script AS
SELECT * FROM read_parquet('parquet/script/*/*.parquet', hive_partitioning = false, union_by_name = true)
UNION ALL BY NAME SELECT * EXCLUDE (filename) FROM spool_script;
CREATE OR REPLACE TEMP VIEW all_exec_script AS
SELECT * FROM read_parquet('parquet/exec_script/*/*.parquet', hive_partitioning = false, union_by_name = true)
UNION ALL BY NAME SELECT * EXCLUDE (filename) FROM spool_exec_script;
CREATE OR REPLACE TEMP VIEW all_log AS
SELECT * FROM read_parquet('parquet/log/*/*.parquet', hive_partitioning = false, union_by_name = true)
UNION ALL BY NAME SELECT * EXCLUDE (filename) FROM spool_log;
CREATE OR REPLACE TEMP VIEW all_log_stat AS
SELECT * FROM read_parquet('parquet/log_stat/*/*.parquet', hive_partitioning = false, union_by_name = true)
UNION ALL BY NAME SELECT * EXCLUDE (filename) FROM spool_log_stat;

CREATE OR REPLACE TEMP VIEW all_turn AS
SELECT * FROM read_parquet('parquet/turn/*/*.parquet', hive_partitioning = false, union_by_name = true)
UNION ALL BY NAME SELECT * EXCLUDE (filename) FROM spool_turn;

-- 사용자용 뷰
CREATE OR REPLACE TEMP VIEW exec_command AS
SELECT c.*, e.environ FROM all_exec_command c LEFT JOIN all_environ e ON e.sha256 = c.environ_sha256;

CREATE OR REPLACE TEMP VIEW exec_state_latest AS
SELECT exec_id,
       arg_max(state, ts) AS state,
       arg_max(state, ts) FILTER (WHERE state <> 'deleted') AS outcome,
       arg_max(exit_code, ts) FILTER (WHERE exit_code IS NOT NULL) AS exit_code,
       min(ts) AS first_at, max(ts) AS last_at
FROM exec_status GROUP BY exec_id;

CREATE OR REPLACE TEMP VIEW script AS
SELECT x.exec_id, x.path, x.interpreter, x.kind, x.sha256, s.size, s.content, x.ts
FROM all_exec_script x LEFT JOIN all_script s USING (sha256);

CREATE OR REPLACE TEMP VIEW log AS
SELECT l.exec_id, l.path, l.stream, l.ts,
       st."exists", st.bytes, st.mtime
FROM all_log l
LEFT JOIN (SELECT exec_id, path, arg_max("exists", ts) AS "exists", arg_max(bytes, ts) AS bytes, arg_max(mtime, ts) AS mtime
           FROM all_log_stat GROUP BY ALL) st USING (exec_id, path);

CREATE OR REPLACE TEMP VIEW execs AS
SELECT c.exec_id, c.tier, c.agent, c.started_at, s.state, s.outcome, s.exit_code,
       s.last_at - c.started_at AS took, c.session_id, c.tool_use_id, c.cwd, c.command, l.path AS log_path
FROM all_exec_command c
LEFT JOIN exec_state_latest s USING (exec_id)
LEFT JOIN (SELECT exec_id, any_value(path) AS path FROM all_log GROUP BY exec_id) l USING (exec_id);

-- B단계 실행을 그것을 띄운 A단계 Bash 호출에 잇는다 (같은 세션, xr run 또는 run-long 같은 감독 명령 호출, 시작 시각이 A 실행 구간 안)
CREATE OR REPLACE TEMP VIEW exec_parent AS
SELECT b.exec_id, a.exec_id AS parent_exec_id, a.tool_use_id AS parent_tool_use_id
FROM all_exec_command b
JOIN all_exec_command a
  ON a.tier = 'A' AND b.tier = 'B' AND a.session_id = b.session_id
 AND (a.command LIKE '%xr run%' OR a.command LIKE '%run-long%')
 AND b.started_at >= a.started_at
 AND b.started_at <= coalesce((SELECT max(ts) FROM exec_status s WHERE s.exec_id = a.exec_id AND s.state <> 'running'), now())
QUALIFY row_number() OVER (PARTITION BY b.exec_id ORDER BY a.started_at DESC) = 1;

-- 계측: 실행 1건의 소요 시간, 출력 크기, 오류 분류, 명령 지문, 작업 단위
-- hidden_failure = 성공으로 끝났지만 오류 문구가 있고, 종료 코드가 가려졌거나 그 문구가 stderr에 있던 실행
CREATE OR REPLACE TEMP VIEW exec_metrics AS
SELECT c.exec_id, c.tier, c.agent, c.session_id, c.agent_id, c.turn_seq, c.turn_id, c.started_at,
       c.cmd_head, c.cmd_fp, c.cmd_norm, c.exit_masked, s.outcome, s.exit_code,
       coalesce(f.duration_ms, epoch_ms(s.last_at) - epoch_ms(c.started_at)) AS ms,
       f.stdout_bytes, f.stderr_bytes, f.error_class, f.error_stream, f.error_line,
       coalesce(s.outcome = 'succeeded' AND f.error_class IS NOT NULL
                AND (c.exit_masked OR f.error_stream = 'stderr'), false) AS hidden_failure,
       c.cwd, c.command
FROM all_exec_command c
LEFT JOIN exec_state_latest s USING (exec_id)
LEFT JOIN (SELECT exec_id,
                  arg_max(duration_ms, ts) FILTER (WHERE duration_ms IS NOT NULL) AS duration_ms,
                  arg_max(stdout_bytes, ts) FILTER (WHERE stdout_bytes IS NOT NULL) AS stdout_bytes,
                  arg_max(stderr_bytes, ts) FILTER (WHERE stderr_bytes IS NOT NULL) AS stderr_bytes,
                  arg_max(error_class, ts) FILTER (WHERE error_class IS NOT NULL) AS error_class,
                  arg_max(error_stream, ts) FILTER (WHERE error_class IS NOT NULL) AS error_stream,
                  arg_max(error_line, ts) FILTER (WHERE error_class IS NOT NULL) AS error_line
           FROM exec_status GROUP BY exec_id) f USING (exec_id);

-- 작업 단위(사용자 발화 1회): 벽시계 시간, 실행 수, 실행 시간 합, 실패와 가려진 실패
CREATE OR REPLACE TEMP VIEW turns AS
WITH t AS (
  SELECT turn_id, any_value(session_id) AS session_id, any_value(agent) AS agent, any_value(turn_seq) AS turn_seq,
         min(ts) FILTER (WHERE phase = 'start') AS started_at, max(ts) FILTER (WHERE phase = 'end') AS ended_at,
         any_value(prompt_chars) FILTER (WHERE phase = 'start') AS prompt_chars, any_value(cwd) AS cwd
  FROM all_turn GROUP BY turn_id)
SELECT t.turn_id, t.session_id, coalesce(any_value(t.agent), any_value(m.agent)) AS agent, t.turn_seq, t.started_at, t.ended_at,
       round(epoch(t.ended_at - t.started_at), 1) AS wall_s,
       count(m.exec_id) AS execs, round(coalesce(sum(m.ms), 0) / 1000.0, 1) AS exec_s,
       count(m.exec_id) FILTER (WHERE m.outcome = 'failed') AS failed,
       count(m.exec_id) FILTER (WHERE m.hidden_failure) AS hidden_failures,
       coalesce(sum(m.stdout_bytes), 0) AS stdout_bytes, t.prompt_chars, t.cwd
FROM t LEFT JOIN exec_metrics m USING (turn_id)
GROUP BY ALL;

-- 명령 지문별 통계: 횟수, 시간 합, 중앙값·p90, 실패와 가려진 실패
CREATE OR REPLACE TEMP VIEW fp_stats AS
SELECT cmd_fp, any_value(cmd_head) AS cmd_head, any_value(cmd_norm) AS cmd_norm, count(*) AS n,
       round(sum(ms) / 1000.0, 1) AS total_s, round(median(ms) / 1000.0, 2) AS p50_s,
       round(quantile_cont(ms, 0.9) / 1000.0, 2) AS p90_s,
       count(*) FILTER (WHERE outcome = 'failed') AS failed,
       count(*) FILTER (WHERE hidden_failure) AS hidden_failures,
       count(*) FILTER (WHERE exit_masked) AS masked
FROM exec_metrics WHERE cmd_fp IS NOT NULL
GROUP BY cmd_fp;

-- 시간 집계용: 끝까지 간 실행만(lost는 끝을 알 수 없어 시간이 부풀고, running·backgrounded·killed는 자연 종료가 아님).
-- 시간은 합계가 아니라 중앙값·p90으로 비교한다.
CREATE OR REPLACE TEMP VIEW exec_timing AS
SELECT tier, cmd_head, cmd_fp, outcome, ms, started_at
FROM exec_metrics
WHERE outcome IN ('succeeded', 'failed') AND ms IS NOT NULL;
