//! 빌드된 xr 바이너리를 격리된 XR_HOME에서 실행해 기록 흐름 전체를 확인한다.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xr-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn xr(home: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    xr_in(home, args, stdin, None, None)
}

/// session: CLAUDE_CODE_SESSION_ID 값(None이면 지운다), dir: 작업 디렉터리
fn xr_in(home: &Path, args: &[&str], stdin: Option<&str>, session: Option<&str>, dir: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xr"));
    match session {
        Some(s) => cmd.env("CLAUDE_CODE_SESSION_ID", s),
        None => cmd.env_remove("CLAUDE_CODE_SESSION_ID"),
    };
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    let mut child = cmd
        .args(args)
        .env("XR_HOME", home)
        .env_remove("CLAUDE_PID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(stdin.unwrap_or("").as_bytes()).unwrap();
    drop(pipe);
    child.wait_with_output().unwrap()
}

fn events(home: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    for entry in fs::read_dir(home.join("spool")).unwrap().flatten() {
        let text = fs::read_to_string(entry.path()).unwrap_or_default();
        out.extend(text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()));
    }
    out
}

fn states(home: &Path, exec_id: &str) -> Vec<String> {
    events(home)
        .into_iter()
        .filter(|e| e["type"] == "status" && e["exec_id"] == exec_id)
        .map(|e| e["state"].as_str().unwrap().to_string())
        .collect()
}

fn exec_ids(home: &Path, tier: &str) -> Vec<String> {
    events(home)
        .into_iter()
        .filter(|e| e["type"] == "command" && e["tier"] == tier)
        .map(|e| e["exec_id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn hook_pre_post_records_tier_a() {
    let h = home("hook");
    let pre = r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"toolu_1","session_id":"s1","cwd":"/tmp","tool_input":{"command":"echo hi"}}"#;
    let post = r#"{"hook_event_name":"PostToolUseFailure","tool_name":"Bash","tool_use_id":"toolu_1","error":"Exit code 3","is_interrupt":false}"#;
    assert!(xr(&h, &["hook", "pre"], Some(pre)).status.success());
    assert!(xr(&h, &["hook", "post"], Some(post)).status.success());
    let ids = exec_ids(&h, "A");
    assert_eq!(ids.len(), 1);
    assert_eq!(states(&h, &ids[0]), ["running", "failed"]);
    let failed = events(&h).into_iter().find(|e| e["state"] == "failed").unwrap();
    assert_eq!(failed["exit_code"], 3);
    // 다른 도구와 깨진 입력은 기록하지 않고 0으로 끝난다
    assert!(xr(&h, &["hook", "pre"], Some(r#"{"tool_name":"Read"}"#)).status.success());
    assert!(xr(&h, &["hook", "pre"], Some("not json")).status.success());
    assert_eq!(exec_ids(&h, "A").len(), 1);
}

#[test]
fn run_records_success_log_and_script() {
    let h = home("run-ok");
    let script = h.join("job.sh");
    fs::write(&script, "echo from-job\n").unwrap();
    let out = xr(&h, &["run", "--limit", "20", "--", "bash", script.to_str().unwrap()], None);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let id = exec_ids(&h, "B").pop().unwrap();
    assert_eq!(states(&h, &id), ["running", "succeeded"]);
    let log = fs::read_to_string(h.join("logs").join(format!("{id}.log"))).unwrap();
    assert!(log.contains("from-job"));
    let ev = events(&h);
    assert!(ev.iter().any(|e| e["type"] == "exec_script" && e["exec_id"] == id.as_str() && e["kind"] == "file"));
    assert!(!h.join("run/b").join(format!("{id}.json")).exists());
}

#[test]
fn run_limit_kills_process_group() {
    let h = home("run-limit");
    let out = xr(&h, &["run", "--limit", "1", "--grace", "1", "--", "sh", "-c", "sleep 30 & sleep 30"], None);
    assert_eq!(out.status.code(), Some(124));
    let id = exec_ids(&h, "B").pop().unwrap();
    assert_eq!(states(&h, &id).last().unwrap(), "killed");
}

#[test]
fn run_missing_command_is_127() {
    let h = home("run-127");
    let out = xr(&h, &["run", "--", "/nonexistent/xr-test-command"], None);
    assert_eq!(out.status.code(), Some(127));
    let id = exec_ids(&h, "B").pop().unwrap();
    assert_eq!(states(&h, &id).last().unwrap(), "failed");
}

#[test]
fn gc_marks_lost_and_deleted() {
    let h = home("gc");
    let out = xr(&h, &["begin", "--pid", "999999", "--", "sleep", "1"], None);
    let text = String::from_utf8(out.stdout).unwrap();
    let (id, log) = text.trim().split_once('\t').unwrap();
    fs::write(log, "x").unwrap();
    assert!(xr(&h, &["gc"], None).status.success());
    fs::remove_file(log).unwrap();
    assert!(xr(&h, &["gc"], None).status.success());
    assert_eq!(states(&h, id), ["running", "lost", "deleted"]);
}

#[test]
fn hooks_install_is_idempotent_and_reversible() {
    let h = home("hooks");
    let settings = h.join("settings.json");
    fs::write(&settings, r#"{"hooks":{"PostToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"jq . >> log"}]}]}}"#).unwrap();
    let s = settings.to_str().unwrap();
    assert_eq!(xr(&h, &["hooks", "status", "--settings", s], None).status.code(), Some(1));
    assert!(xr(&h, &["hooks", "install", "--settings", s, "--bin", "/opt/xr"], None).status.success());
    assert!(xr(&h, &["hooks", "install", "--settings", s, "--bin", "/opt/xr"], None).status.success());
    assert_eq!(xr(&h, &["hooks", "status", "--settings", s], None).status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(doc["hooks"]["PostToolUse"].as_array().unwrap().len(), 2, "기존 hook 유지 + xr 1개");
    assert_eq!(doc["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "/opt/xr hook pre");
    assert!(xr(&h, &["hooks", "uninstall", "--settings", s], None).status.success());
    let doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(doc["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(doc["hooks"]["PreToolUse"].as_array().unwrap().len(), 0);
}

#[test]
fn hook_records_turn_fingerprint_and_hidden_error() {
    let h = home("metrics");
    let prompt = r#"{"hook_event_name":"UserPromptSubmit","session_id":"s9","cwd":"/tmp","prompt":"안녕 xr"}"#;
    assert!(xr(&h, &["hook", "prompt"], Some(prompt)).status.success());
    assert!(xr(&h, &["hook", "prompt"], Some(prompt)).status.success());
    let pre = r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"toolu_9","session_id":"s9","cwd":"/tmp","tool_input":{"command":"cd /tmp && make build 2>&1 | tail -5"}}"#;
    let post = r#"{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"toolu_9","session_id":"s9","duration_ms":12,"tool_response":{"stdout":"cc: error\nmake: foo.c: No such file or directory\n","stderr":"","interrupted":false}}"#;
    assert!(xr(&h, &["hook", "pre"], Some(pre)).status.success());
    let out = xr(&h, &["hook", "post"], Some(post));
    assert!(out.status.success());
    // 가려진 실패는 에이전트에게 돌려준다
    let warn: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(warn["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    let text = warn["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(text.contains("[path_missing]: make: foo.c: No such file or directory") && text.contains("종료 코드를 가린다"));
    assert!(xr(&h, &["hook", "stop"], Some(r#"{"hook_event_name":"Stop","session_id":"s9","cwd":"/tmp"}"#)).status.success());
    let ev = events(&h);
    let turns: Vec<&Value> = ev.iter().filter(|e| e["type"] == "turn").collect();
    assert_eq!(turns.iter().map(|t| (t["phase"].as_str().unwrap(), t["turn_seq"].as_u64().unwrap())).collect::<Vec<_>>(), [("start", 1), ("start", 2), ("end", 2)]);
    assert_eq!(turns[0]["prompt_chars"], 5);
    assert!(turns.iter().all(|t| t.get("prompt").is_none()), "발화 내용은 저장하지 않는다");
    let cmd = ev.iter().find(|e| e["type"] == "command").unwrap();
    assert_eq!(cmd["cmd_norm"], "cd <path> && make build 2>&1 | tail <n>");
    assert_eq!((cmd["cmd_head"].as_str(), cmd["exit_masked"].as_bool(), cmd["turn_seq"].as_u64()), (Some("make"), Some(true), Some(2)));
    assert_eq!(cmd["turn_id"], turns[1]["turn_id"]);
    assert_eq!(cmd["cmd_fp"].as_str().unwrap().len(), 16);
    let done = ev.iter().find(|e| e["type"] == "status" && e["state"] == "succeeded").unwrap();
    assert_eq!((done["error_class"].as_str(), done["error_stream"].as_str()), (Some("path_missing"), Some("stdout")));
    assert_eq!(done["error_line"], "make: foo.c: No such file or directory");
    assert_eq!((done["stdout_bytes"].as_u64(), done["stderr_bytes"].as_u64()), (Some(49), Some(0)));
    // 읽기 명령의 stdout은 내용일 뿐이다
    let pre = r#"{"tool_name":"Bash","tool_use_id":"toolu_10","session_id":"s9","cwd":"/tmp","tool_input":{"command":"cat notes.md"}}"#;
    let post = r#"{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"toolu_10","tool_response":{"stdout":"KeyError 설명\n","stderr":""}}"#;
    assert!(xr(&h, &["hook", "pre"], Some(pre)).status.success());
    let out = xr(&h, &["hook", "post"], Some(post));
    assert!(out.status.success() && out.stdout.is_empty(), "알릴 것이 없으면 아무것도 내지 않는다");
    let last = events(&h).into_iter().rfind(|e| e["type"] == "status").unwrap();
    assert!(last["error_class"].is_null());
    // 읽기 명령이라도 도구가 직접 낸 오류 줄은 잡는다
    let pre = r#"{"tool_name":"Bash","tool_use_id":"toolu_11","session_id":"s9","cwd":"/tmp","tool_input":{"command":"ls /nope 2>&1 | tail -1"}}"#;
    let post = r#"{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"toolu_11","tool_response":{"stdout":"ls: /nope: No such file or directory\n","stderr":""}}"#;
    assert!(xr(&h, &["hook", "pre"], Some(pre)).status.success());
    assert!(xr(&h, &["hook", "post"], Some(post)).status.success());
    let last = events(&h).into_iter().rfind(|e| e["type"] == "status").unwrap();
    assert_eq!(last["error_class"], "path_missing");
}

#[test]
fn ps_all_shows_agent_and_hides_stale_a() {
    let h = home("ps-a");
    let pre = r#"{"tool_name":"Bash","tool_use_id":"toolu_live","session_id":"s1","agent_id":"a1234567890","cwd":"/tmp","tool_input":{"command":"sleep 5"}}"#;
    assert!(xr(&h, &["hook", "pre"], Some(pre)).status.success());
    // Claude 프로세스가 사라진 기록: 있을 수 없는 pid
    let dead = r#"{"exec_id":"DEAD","tier":"A","tool_use_id":"toolu_dead","started_at":"2020-01-01T00:00:00Z","cwd":"/tmp","command":"old","claude_pid":2147483646}"#;
    fs::write(h.join("run/a/toolu_dead"), dead).unwrap();
    let text = |args: &[&str]| String::from_utf8(xr(&h, args, None).stdout).unwrap();
    let shown = text(&["ps", "-a"]);
    assert!(shown.contains("a1234567 ") && shown.contains("sleep 5"), "{shown}");
    assert!(!shown.contains("DEAD"), "{shown}");
    assert!(text(&["ps", "-a", "--stale"]).contains("DEAD"));
    assert!(!text(&["ps"]).contains("sleep 5"));
}

fn begin_id(out: Output) -> String {
    String::from_utf8(out.stdout).unwrap().trim().split_once('\t').unwrap().0.to_string()
}

fn latest(home: &Path, session: Option<&str>, dir: Option<&Path>, all: bool) -> Output {
    let mut args = vec!["log-path", "latest"];
    if all {
        args.push("--all");
    }
    xr_in(home, &args, None, session, dir)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn log_path_latest_is_scoped_to_caller() {
    let h = home("latest");
    let (da, db) = (h.join("a"), h.join("b"));
    fs::create_dir_all(&da).unwrap();
    fs::create_dir_all(&db).unwrap();
    let pid = std::process::id().to_string(); // 살아 있는 pid: 실행 중으로 남는다
    // 세션 S1의 작업은 실행 중, 세션 S2의 작업은 더 늦게 시작해 끝났다
    let s1 = begin_id(xr_in(&h, &["begin", "--pid", &pid, "--", "sleep", "1"], None, Some("S1"), Some(&da)));
    std::thread::sleep(std::time::Duration::from_millis(20));
    let s2 = begin_id(xr_in(&h, &["begin", "--pid", &pid, "--", "true"], None, Some("S2"), Some(&db)));
    assert!(xr(&h, &["end", &s2, "--state", "succeeded", "--exit-code", "0"], None).status.success());
    let log = |id: &str| h.join("logs").join(format!("{id}.log")).display().to_string();

    // 세션 기준: 다른 세션의 실행 중 작업에 끌려가지 않는다
    assert_eq!(stdout(&latest(&h, Some("S2"), None, false)), log(&s2));
    assert_eq!(stdout(&latest(&h, Some("S1"), None, false)), log(&s1));
    // 세션이 없으면 현재 디렉터리 아래
    assert_eq!(stdout(&latest(&h, None, Some(&da), false)), log(&s1));
    assert_eq!(stdout(&latest(&h, None, Some(&h), false)), log(&s2));
    // --all은 실행 중 여부와 상관없이 가장 늦게 시작한 것
    assert_eq!(stdout(&latest(&h, Some("S1"), None, true)), log(&s2));
    // 범위 안에 기록이 없으면 다른 세션 로그를 내놓지 않고 실패한다
    let none = latest(&h, Some("S3"), None, false);
    assert!(!none.status.success());
    assert!(stdout(&none).is_empty());
}
