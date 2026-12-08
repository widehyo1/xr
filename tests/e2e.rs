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
    let mut child = Command::new(env!("CARGO_BIN_EXE_xr"))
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
