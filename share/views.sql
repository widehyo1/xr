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
SELECT c.exec_id, c.tier, c.started_at, s.state, s.outcome, s.exit_code,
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
