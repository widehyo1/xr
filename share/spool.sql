-- xr spool 뷰: 정리 전 이벤트(spool/*.jsonl)를 테이블별로 나눈다. XR_HOME을 현재 디렉터리로 두고 .read 한다.

CREATE OR REPLACE TEMP VIEW raw AS
SELECT json AS j, filename FROM read_ndjson_objects('spool/*.jsonl', filename = true);

CREATE OR REPLACE TEMP VIEW spool_exec_command AS
SELECT j->>'exec_id' AS exec_id, j->>'tier' AS tier, j->>'tool_use_id' AS tool_use_id,
       j->>'session_id' AS session_id, j->>'agent' AS agent, j->>'host' AS host,
       j->>'user' AS account, CAST(j->>'uid' AS INTEGER) AS uid, j->>'cwd' AS cwd,
       j->>'command' AS command, CAST(j->'argv' AS VARCHAR[]) AS argv,
       j->>'environ_sha256' AS environ_sha256, j->>'environ_source' AS environ_source,
       CAST(j->>'pid' AS INTEGER) AS pid, CAST(j->>'pgid' AS INTEGER) AS pgid,
       CAST(j->>'run_in_background' AS BOOLEAN) AS run_in_background,
       j->>'description' AS description, CAST(j->>'ts' AS TIMESTAMPTZ) AS started_at,
       j->>'agent_id' AS agent_id, CAST(j->>'turn_seq' AS INTEGER) AS turn_seq, j->>'turn_id' AS turn_id,
       j->>'cmd_fp' AS cmd_fp, j->>'cmd_norm' AS cmd_norm, j->>'cmd_head' AS cmd_head,
       CAST(j->>'exit_masked' AS BOOLEAN) AS exit_masked,
       j->>'output_path' AS output_path, j->>'transcript_path' AS transcript_path, filename
FROM raw WHERE j->>'type' = 'command';

CREATE OR REPLACE TEMP VIEW spool_environ AS
SELECT j->>'sha256' AS sha256, json_transform(j->'environ', '"MAP(VARCHAR, VARCHAR)"') AS environ,
       CAST(j->>'ts' AS TIMESTAMPTZ) AS first_seen, filename
FROM raw WHERE j->>'type' = 'env';

CREATE OR REPLACE TEMP VIEW spool_exec_status AS
SELECT j->>'exec_id' AS exec_id, CAST(j->>'ts' AS TIMESTAMPTZ) AS ts, j->>'state' AS state,
       CAST(j->>'exit_code' AS INTEGER) AS exit_code, j->>'detail' AS detail,
       CAST(j->>'duration_ms' AS BIGINT) AS duration_ms, j->>'background_task_id' AS background_task_id,
       CAST(j->>'stdout_bytes' AS BIGINT) AS stdout_bytes, CAST(j->>'stderr_bytes' AS BIGINT) AS stderr_bytes,
       j->>'error_class' AS error_class, j->>'error_stream' AS error_stream, j->>'error_line' AS error_line, filename
FROM raw WHERE j->>'type' = 'status';

CREATE OR REPLACE TEMP VIEW spool_turn AS
SELECT j->>'turn_id' AS turn_id, j->>'session_id' AS session_id, j->>'agent' AS agent,
       CAST(j->>'turn_seq' AS INTEGER) AS turn_seq,
       j->>'phase' AS phase, j->>'cwd' AS cwd, CAST(j->>'prompt_chars' AS BIGINT) AS prompt_chars,
       CAST(j->>'ts' AS TIMESTAMPTZ) AS ts, filename
FROM raw WHERE j->>'type' = 'turn';

CREATE OR REPLACE TEMP VIEW spool_script AS
SELECT j->>'sha256' AS sha256, CAST(j->>'size' AS BIGINT) AS size, j->>'first_path' AS first_path,
       CAST(j->>'ts' AS TIMESTAMPTZ) AS first_seen, t.content, r.filename
FROM raw r LEFT JOIN read_text('scripts/*') t ON t.filename = 'scripts/' || (r.j->>'sha256')
WHERE j->>'type' = 'script';

CREATE OR REPLACE TEMP VIEW spool_exec_script AS
SELECT j->>'exec_id' AS exec_id, j->>'sha256' AS sha256, j->>'path' AS path,
       j->>'interpreter' AS interpreter, j->>'kind' AS kind, CAST(j->>'ts' AS TIMESTAMPTZ) AS ts, filename
FROM raw WHERE j->>'type' = 'exec_script';

CREATE OR REPLACE TEMP VIEW spool_log AS
SELECT j->>'exec_id' AS exec_id, j->>'path' AS path, j->>'stream' AS stream,
       CAST(j->>'ts' AS TIMESTAMPTZ) AS ts, filename
FROM raw WHERE j->>'type' = 'log';

CREATE OR REPLACE TEMP VIEW spool_log_stat AS
SELECT j->>'exec_id' AS exec_id, j->>'path' AS path, CAST(j->>'exists' AS BOOLEAN) AS "exists",
       CAST(j->>'bytes' AS BIGINT) AS bytes, CAST(j->>'mtime' AS TIMESTAMPTZ) AS mtime,
       CAST(j->>'ts' AS TIMESTAMPTZ) AS ts, filename
FROM raw WHERE j->>'type' = 'log_stat';

