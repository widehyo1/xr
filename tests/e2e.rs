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
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("ANTIGRAVITY_ROOT_CONVERSATION_ID")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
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

fn select(home: &Path, args: &[&str], session: Option<&str>, dir: &Path) -> Output {
    let mut all = vec!["select"];
    all.extend_from_slice(args);
    xr_in(home, &all, None, session, Some(dir))
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn select_here_picks_the_only_running_and_reports_several() {
    let h = home("select");
    let (da, db) = (h.join("a"), h.join("b"));
    fs::create_dir_all(&da).unwrap();
    fs::create_dir_all(&db).unwrap();
    let pid = std::process::id().to_string(); // 살아 있는 pid: 실행 중으로 남는다
    let begin = |dir: &Path, cmd: &str| begin_id(xr_in(&h, &["begin", "--pid", &pid, "--", cmd], None, None, Some(dir)));
    let log = |id: &str| format!("{id}\t{}", h.join("logs").join(format!("{id}.log")).display());

    // 실행 기록이 없으면 실패하고 아무것도 내놓지 않는다
    let none = select(&h, &[], None, &da);
    assert!(!none.status.success() && stdout(&none).is_empty());

    // a에서 끝난 것 하나: 실행 중인 것이 없으면 가장 최근 것
    let done = begin(&da, "true");
    assert!(xr(&h, &["end", &done, "--state", "succeeded", "--exit-code", "0"], None).status.success());
    assert_eq!(stdout(&select(&h, &[], None, &da)), log(&done));

    // a에서 실행 중인 것 하나: 끝난 것이 더 있어도 그것을 고른다. 다른 디렉터리(b)의 실행에는 끌려가지 않는다
    std::thread::sleep(std::time::Duration::from_millis(20));
    let a1 = begin(&da, "sleep-a1");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let b1 = begin(&db, "sleep-b1");
    assert_eq!(stdout(&select(&h, &[], None, &da)), log(&a1));
    assert_eq!(stdout(&select(&h, &[], None, &db)), log(&b1));
    // 호출한 세션이 다른 곳에서 띄운 실행이 없으면 디렉터리 기준 그대로다
    assert_eq!(stdout(&select(&h, &[], Some("S9"), &da)), log(&a1));

    // 둘을 다 포함하는 위치에서는 고르지 않고 후보를 내놓는다(종료 코드 3)
    let both = select(&h, &[], None, &h);
    assert_eq!(both.status.code(), Some(3));
    let text = stdout(&both);
    assert!(text.contains(&a1) && text.contains(&b1) && !text.contains(&done), "{text}");
    assert!(text.contains("sleep-a1") && text.contains("running"), "{text}");

    // latest는 실행 중 여부와 상관없이 가장 늦게 시작한 것, 앞부분은 그 실행, 로그 없는 ID는 그대로
    assert_eq!(stdout(&select(&h, &["latest"], None, &h)), log(&b1));
    assert_eq!(stdout(&select(&h, &[&a1[..a1.len() - 4]], None, &db)), log(&a1));
    assert_eq!(String::from_utf8_lossy(&select(&h, &["toolu_x"], None, &da).stdout), "toolu_x\t\n");

    // --list: 실행 중인 것 다음에 끝난 것
    let listed = stdout(&select(&h, &["--list"], None, &da));
    let ids: Vec<&str> = listed.lines().map(|l| l.split('\t').next().unwrap()).collect();
    assert_eq!(ids, vec![a1.as_str(), done.as_str()], "{listed}");
}

#[test]
fn select_here_spans_worktrees_of_the_same_repo() {
    let h = home("select-wt");
    let (repo, wt, other) = (h.join("repo"), h.join("repo-wt"), h.join("other"));
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&other).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(&repo, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    let pid = std::process::id().to_string();
    let in_wt = begin_id(xr_in(&h, &["begin", "--pid", &pid, "--", "deploy"], None, None, Some(&wt)));
    let _elsewhere = begin_id(xr_in(&h, &["begin", "--pid", &pid, "--", "unrelated"], None, None, Some(&other)));
    // 주 작업 폴더에서 불러도 worktree에서 띄운 실행이 "여기"다
    assert!(stdout(&select(&h, &[], None, &repo)).starts_with(&in_wt));
    let shown = String::from_utf8(xr_in(&h, &["ps", "--here", repo.to_str().unwrap()], None, None, None).stdout).unwrap();
    assert!(shown.contains("deploy") && !shown.contains("unrelated"), "{shown}");
}

fn http_get(port: u16, target: &str, host: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut s, &mut raw).unwrap();
    let code = raw.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, raw.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}

#[test]
fn serve_lists_execs_and_reads_logs_on_loopback_only() {
    let h = home("serve");
    let pid = std::process::id().to_string();
    let id = begin_id(xr_in(&h, &["begin", "--pid", &pid, "--", "job"], None, None, Some(&h)));
    fs::write(h.join("logs").join(format!("{id}.log")), "=== 1. 준비\nline two\n=== 2. 실행\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_xr"))
        .args(["serve", "--port", "0", "--cwd", h.to_str().unwrap()])
        .env("XR_HOME", &h)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line).unwrap();
    let port: u16 = line.trim().trim_end_matches('/').rsplit(':').next().unwrap().parse().unwrap();
    let host = format!("127.0.0.1:{port}");
    let get = |t: &str| http_get(port, t, &host);
    let json = |t: &str| serde_json::from_str::<Value>(&get(t).1).unwrap();

    assert!(get("/").1.contains("<title>xr</title>"));
    let list = json("/api/list");
    assert_eq!(list["items"][0]["exec_id"], id.as_str());
    assert_eq!(list["items"][0]["running"], true);
    assert_eq!(json(&format!("/api/exec?id={id}"))["command"], "job");
    let whole = json(&format!("/api/log?id={id}"));
    assert_eq!(whole["text"], "=== 1. 준비\nline two\n=== 2. 실행\n");
    // 이어 읽기: next부터는 새로 붙은 부분만
    let next = whole["next"].as_u64().unwrap();
    let mut f = fs::OpenOptions::new().append(true).open(h.join("logs").join(format!("{id}.log"))).unwrap();
    f.write_all("more\n".as_bytes()).unwrap();
    assert_eq!(json(&format!("/api/log?id={id}&from={next}"))["text"], "more\n");
    let hits = json(&format!("/api/log?id={id}&grep=%5E%3D%3D%3D+"));
    assert_eq!(hits["matches"], 2);
    assert_eq!(hits["text"], "1:=== 1. 준비\n3:=== 2. 실행");
    // 기록에 없는 ID·경로 밖 파일·다른 Host는 읽히지 않는다
    assert_eq!(get("/api/log?id=nope").0, 404);
    assert_eq!(get("/api/script?sha=..%2F..%2Fspool").0, 400);
    assert_eq!(http_get(port, "/api/list", "evil.example").0, 403);
    child.kill().unwrap();
    let _ = child.wait();
}

#[test]
fn agy_hook_lifecycle_records_turn_failure_and_deferred_warning() {
    let h = home("agy-hook");
    let art = h.join("brain/conv-1");
    let tr = art.join(".system_generated/logs/transcript_full.jsonl");
    let ss = serde_json::json!({
        "hookEventName": "SessionStart", "conversationId": "conv-1", "rootConversationId": "conv-1",
        "cwd": "/tmp", "artifactDirectoryPath": art, "transcriptPath": tr
    })
    .to_string();
    assert_eq!(stdout(&xr(&h, &["hook", "session-start", "--agent", "agy"], Some(&ss))), "{}");

    // PreInvocation(0) opens turn 1
    let pi0 = serde_json::json!({
        "hookEventName": "PreInvocation", "conversationId": "conv-1", "rootConversationId": "conv-1",
        "cwd": "/tmp", "invocationNum": 0, "lastUserInput": "빌드해줘"
    })
    .to_string();
    assert_eq!(stdout(&xr(&h, &["hook", "prompt", "--agent", "agy"], Some(&pi0))), "{}");

    // Failing command: agy leaves error="" and puts exit code in result
    let pre1 = serde_json::json!({
        "hookEventName": "PreToolUse", "conversationId": "conv-1", "rootConversationId": "conv-1",
        "cwd": "/tmp", "stepIdx": 2, "artifactDirectoryPath": art, "transcriptPath": tr,
        "toolCall": {"id": "call_fail", "name": "run_command", "args": {"CommandLine": "sh -c 'echo boom >&2; exit 3'", "toolSummary": "Fail test"}}
    })
    .to_string();
    let post1 = serde_json::json!({
        "hookEventName": "PostToolUse", "conversationId": "conv-1", "rootConversationId": "conv-1",
        "cwd": "/tmp", "stepIdx": 2, "error": "",
        "result": "Command exited with code 3.\n\nCommand output:\nboom\r\n",
        "toolCall": {"id": "call_fail", "name": "run_command", "args": {"CommandLine": "sh -c 'echo boom >&2; exit 3'"}}
    })
    .to_string();
    assert_eq!(stdout(&xr(&h, &["hook", "pre", "--agent", "agy"], Some(&pre1))), "{}");
    assert_eq!(stdout(&xr(&h, &["hook", "post", "--agent", "agy"], Some(&post1))), "{}");

    // Hidden failure: exit 0 + masked + error text -> queued for next PreInvocation
    let pre2 = serde_json::json!({
        "hookEventName": "PreToolUse", "conversationId": "sub-1", "rootConversationId": "conv-1",
        "cwd": "/tmp", "stepIdx": 4, "artifactDirectoryPath": art, "transcriptPath": tr,
        "toolCall": {"id": "call_mask", "name": "run_command", "args": {"CommandLine": "make build 2>&1 | tail -5"}}
    })
    .to_string();
    let post2 = serde_json::json!({
        "hookEventName": "PostToolUse", "conversationId": "sub-1", "rootConversationId": "conv-1",
        "cwd": "/tmp", "stepIdx": 4, "error": "",
        "result": "Command exited with code 0.\n\nCommand output:\nmake: foo.c: No such file or directory\n",
        "toolCall": {"id": "call_mask", "name": "run_command", "args": {"CommandLine": "make build 2>&1 | tail -5"}}
    })
    .to_string();
    assert_eq!(stdout(&xr(&h, &["hook", "pre"], Some(&pre2))), "{}");
    assert_eq!(stdout(&xr(&h, &["hook", "post"], Some(&post2))), "{}");

    // Next PreInvocation on sub-1 consumes the warning via injectSteps and does not open a new turn
    let pi1 = serde_json::json!({
        "hookEventName": "PreInvocation", "conversationId": "sub-1", "rootConversationId": "conv-1",
        "cwd": "/tmp", "invocationNum": 1, "lastUserInput": "빌드해줘"
    })
    .to_string();
    let out_pi1 = xr(&h, &["hook", "prompt", "--agent", "agy"], Some(&pi1));
    let injected: Value = serde_json::from_slice(&out_pi1.stdout).unwrap();
    let msg = injected["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
    assert!(msg.contains("[path_missing]") && msg.contains("종료 코드를 가린다"), "{msg}");
    // Second PreInvocation has no warning left
    assert_eq!(stdout(&xr(&h, &["hook", "prompt", "--agent", "agy"], Some(&pi1))), "{}");

    // Stop closes turn 1 and returns decision=stop
    let stop = serde_json::json!({
        "hookEventName": "Stop", "conversationId": "conv-1", "rootConversationId": "conv-1", "cwd": "/tmp"
    })
    .to_string();
    let stop_out: Value = serde_json::from_slice(&xr(&h, &["hook", "stop", "--agent", "agy"], Some(&stop)).stdout).unwrap();
    assert_eq!(stop_out["decision"], "stop");

    let ev = events(&h);
    let cmds: Vec<&Value> = ev.iter().filter(|e| e["type"] == "command").collect();
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0]["agent"], "agy");
    assert_eq!(cmds[0]["session_id"], "conv-1");
    assert!(cmds[0]["agent_id"].is_null());
    assert!(cmds[0]["output_path"].as_str().unwrap().ends_with("steps/2/output.txt"));
    // Subagent mapped to root session_id + child agent_id
    assert_eq!(cmds[1]["session_id"], "conv-1");
    assert_eq!(cmds[1]["agent_id"], "sub-1");

    let fail_st = ev.iter().find(|e| e["type"] == "status" && e["state"] == "failed").unwrap();
    assert_eq!(fail_st["exit_code"], 3);
    let turns: Vec<&Value> = ev.iter().filter(|e| e["type"] == "turn").collect();
    assert_eq!(turns.len(), 2, "PreInvocation(1) must not open a second turn");
    assert_eq!(turns[0]["agent"], "agy");
    assert_eq!(turns[0]["prompt_chars"], 4);
}

#[test]
fn codex_hook_lifecycle_handles_string_tool_response_and_native_turn_id() {
    let h = home("codex-hook");
    let prompt = r#"{"hook_event_name":"UserPromptSubmit","session_id":"cx-1","turn_id":"turn_native_1","permission_mode":"default","cwd":"/tmp","prompt":"test"}"#;
    let pre = r#"{"hook_event_name":"PreToolUse","session_id":"cx-1","turn_id":"turn_native_1","permission_mode":"default","cwd":"/tmp","tool_name":"Bash","tool_use_id":"call_cx_1","tool_input":{"command":"make build 2>&1 | tail -3"},"transcript_path":"/tmp/rollout.jsonl"}"#;
    let post = r#"{"hook_event_name":"PostToolUse","session_id":"cx-1","turn_id":"turn_native_1","permission_mode":"default","cwd":"/tmp","tool_name":"Bash","tool_use_id":"call_cx_1","tool_input":{"command":"make build 2>&1 | tail -3"},"tool_response":"make: missing.c: No such file or directory\n"}"#;
    let stop = r#"{"hook_event_name":"Stop","session_id":"cx-1","turn_id":"turn_native_1","permission_mode":"default","cwd":"/tmp"}"#;

    assert!(xr(&h, &["hook", "prompt", "--agent", "codex"], Some(prompt)).status.success());
    assert!(xr(&h, &["hook", "pre", "--agent", "codex"], Some(pre)).status.success());
    let post_out = xr(&h, &["hook", "post", "--agent", "codex"], Some(post));
    assert!(post_out.status.success());
    let warn: Value = serde_json::from_slice(&post_out.stdout).unwrap();
    assert!(warn["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("[path_missing]"));
    assert!(xr(&h, &["hook", "stop", "--agent", "codex"], Some(stop)).status.success());

    let ev = events(&h);
    let cmd = ev.iter().find(|e| e["type"] == "command").unwrap();
    assert_eq!(cmd["agent"], "codex");
    assert_eq!(cmd["turn_id"], "turn_native_1");
    assert_eq!(cmd["transcript_path"], "/tmp/rollout.jsonl");
    assert!(ev.iter().any(|e| e["type"] == "status" && e["state"] == "exited" && e["exit_code"].is_null()));
}

#[test]
fn hooks_install_agy_and_codex_are_idempotent_and_preserve_existing() {
    let h = home("hooks-multi");
    // agy: top-level named hook map
    let agy_cfg = h.join("agy-hooks.json");
    fs::write(&agy_cfg, r#"{"other-hook":{"Stop":[{"type":"command","command":"echo keep"}]}}"#).unwrap();
    let a = agy_cfg.to_str().unwrap();
    assert_eq!(xr(&h, &["hooks", "status", "--target", "agy", "--settings", a], None).status.code(), Some(1));
    assert!(xr(&h, &["hooks", "install", "--target", "agy", "--settings", a, "--bin", "/opt/xr"], None).status.success());
    assert!(xr(&h, &["hooks", "install", "--target", "agy", "--settings", a, "--bin", "/opt/xr"], None).status.success());
    assert_eq!(xr(&h, &["hooks", "status", "--target", "agy", "--settings", a], None).status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&fs::read(&agy_cfg).unwrap()).unwrap();
    assert!(doc.get("other-hook").is_some());
    assert_eq!(doc["xr"]["PreToolUse"][0]["matcher"], "run_command");
    assert_eq!(doc["xr"]["PreToolUse"][0]["hooks"][0]["command"], "/opt/xr hook pre --agent agy");
    assert_eq!(doc["xr"]["PreInvocation"][0]["command"], "/opt/xr hook prompt --agent agy");
    assert!(xr(&h, &["hooks", "uninstall", "--target", "agy", "--settings", a], None).status.success());
    let doc: Value = serde_json::from_slice(&fs::read(&agy_cfg).unwrap()).unwrap();
    assert!(doc.get("other-hook").is_some() && doc.get("xr").is_none());

    // codex: {"hooks": {...}}
    let cx_cfg = h.join("codex-hooks.json");
    fs::write(&cx_cfg, r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo keep"}]}]}}"#).unwrap();
    let c = cx_cfg.to_str().unwrap();
    assert_eq!(xr(&h, &["hooks", "status", "--target", "codex", "--settings", c], None).status.code(), Some(1));
    assert!(xr(&h, &["hooks", "install", "--target", "codex", "--settings", c, "--bin", "/opt/xr"], None).status.success());
    assert_eq!(xr(&h, &["hooks", "status", "--target", "codex", "--settings", c], None).status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&fs::read(&cx_cfg).unwrap()).unwrap();
    assert_eq!(doc["hooks"]["Stop"].as_array().unwrap().len(), 2);
    assert_eq!(doc["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "/opt/xr hook pre --agent codex");
    assert!(xr(&h, &["hooks", "uninstall", "--target", "codex", "--settings", c], None).status.success());
    let doc: Value = serde_json::from_slice(&fs::read(&cx_cfg).unwrap()).unwrap();
    assert_eq!(doc["hooks"]["Stop"].as_array().unwrap().len(), 1);
}

#[test]
fn codex_uninstall_preserves_other_handlers_in_shared_matcher() {
    let h = home("codex-shared-handler");
    let cfg = h.join("hooks.json");
    fs::write(&cfg, r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"/opt/xr hook pre --agent codex"},{"type":"command","command":"guard"}]},{"matcher":"Other","hooks":[]}]}}"#).unwrap();
    let c = cfg.to_str().unwrap();
    assert!(xr(&h, &["hooks", "uninstall", "--target", "codex", "--settings", c], None).status.success());
    let doc: Value = serde_json::from_slice(&fs::read(cfg).unwrap()).unwrap();
    assert_eq!(doc["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "guard");
    assert_eq!(doc["hooks"]["PreToolUse"][1]["matcher"], "Other");
}

#[test]
fn serve_supports_agy_background_log_and_tier_all_filter() {
    let h = home("serve-agy");
    let art = h.join("brain/conv-bg");
    let step_out = art.join(".system_generated/steps/2/output.txt");
    let task_log = art.join(".system_generated/tasks/task-7.log");
    fs::create_dir_all(step_out.parent().unwrap()).unwrap();
    fs::create_dir_all(task_log.parent().unwrap()).unwrap();
    fs::write(&step_out, "Command exited with code 0.\n\nCommand output:\nnormal-step-out\n").unwrap();
    fs::write(&task_log, "bg-line-1\nbg-line-2\n").unwrap();

    // 1. Normal A-tier agy command (has output_path, no log event)
    let pre_a = serde_json::json!({
        "hookEventName": "PreToolUse", "conversationId": "conv-bg", "rootConversationId": "conv-bg",
        "cwd": h, "stepIdx": 2, "artifactDirectoryPath": art,
        "toolCall": {"id": "call_a", "name": "run_command", "args": {"CommandLine": "echo normal"}}
    })
    .to_string();
    let post_a = serde_json::json!({
        "hookEventName": "PostToolUse", "conversationId": "conv-bg", "rootConversationId": "conv-bg",
        "cwd": h, "stepIdx": 2, "error": "", "result": "Command exited with code 0.\n\nCommand output:\nnormal-step-out\n",
        "toolCall": {"id": "call_a", "name": "run_command", "args": {"CommandLine": "echo normal"}}
    })
    .to_string();
    assert!(xr(&h, &["hook", "pre", "--agent", "agy"], Some(&pre_a)).status.success());
    assert!(xr(&h, &["hook", "post", "--agent", "agy"], Some(&post_a)).status.success());

    // 2. Backgrounded agy command (emits background_task_id + log event stream="task")
    let pre_bg = serde_json::json!({
        "hookEventName": "PreToolUse", "conversationId": "conv-bg", "rootConversationId": "conv-bg",
        "cwd": h, "stepIdx": 4, "artifactDirectoryPath": art,
        "toolCall": {"id": "call_bg", "name": "run_command", "args": {"CommandLine": "sleep 30"}}
    })
    .to_string();
    let post_bg = serde_json::json!({
        "hookEventName": "PostToolUse", "conversationId": "conv-bg", "rootConversationId": "conv-bg",
        "cwd": h, "stepIdx": 4, "error": "",
        "result": format!("Tool is running as a background task with task id: conv-bg/task-7\nTask logs are available at: file://{}\n", task_log.display()),
        "toolCall": {"id": "call_bg", "name": "run_command", "args": {"CommandLine": "sleep 30"}}
    })
    .to_string();
    assert!(xr(&h, &["hook", "pre", "--agent", "agy"], Some(&pre_bg)).status.success());
    assert!(xr(&h, &["hook", "post", "--agent", "agy"], Some(&post_bg)).status.success());

    let mut child = Command::new(env!("CARGO_BIN_EXE_xr"))
        .args(["serve", "--port", "0", "--cwd", h.to_str().unwrap()])
        .env("XR_HOME", &h)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line).unwrap();
    let port: u16 = line.trim().trim_end_matches('/').rsplit(':').next().unwrap().parse().unwrap();
    let host = format!("127.0.0.1:{port}");
    let json = |t: &str| serde_json::from_str::<Value>(&http_get(port, t, &host).1).unwrap();

    // Default tier="b" shows only the backgrounded agy task (with log event)
    let list_b = json("/api/list");
    assert_eq!(list_b["default_tier"], "b");
    assert_eq!(list_b["items"].as_array().unwrap().len(), 1);
    assert_eq!(list_b["items"][0]["agent"], "agy");
    assert_eq!(list_b["items"][0]["state"], "backgrounded");
    let bg_id = list_b["items"][0]["exec_id"].as_str().unwrap().to_string();
    assert!(json(&format!("/api/log?id={bg_id}"))["text"].as_str().unwrap().contains("bg-line-2"));

    // tier="all" includes the normal A-tier agy command (steps/2/output.txt)
    let list_all = json("/api/list?tier=all&agent=agy");
    assert_eq!(list_all["items"].as_array().unwrap().len(), 2);
    let a_id = list_all["items"].as_array().unwrap().iter().find(|i| i["command"] == "echo normal").unwrap()["exec_id"].as_str().unwrap().to_string();
    assert!(json(&format!("/api/log?id={a_id}"))["text"].as_str().unwrap().contains("normal-step-out"));

    // Agent filter excludes agy when filtering for claude
    assert_eq!(json("/api/list?tier=all&agent=claude")["items"].as_array().unwrap().len(), 0);

    child.kill().unwrap();
    let _ = child.wait();
}

#[test]
fn agy_canceled_a_tier_reaped_on_gc_and_stop() {
    let h = home("agy-canceled");
    let art = h.join("brain/conv-cancel");
    let step_out = art.join(".system_generated/steps/11/output.txt");
    fs::create_dir_all(step_out.parent().unwrap()).unwrap();

    // PreToolUse만 기록되고 PostToolUse 없이 output.txt에 취소 문구만 남은 경우
    let pre = serde_json::json!({
        "hookEventName": "PreToolUse", "conversationId": "conv-cancel", "rootConversationId": "conv-cancel",
        "cwd": h, "stepIdx": 11, "artifactDirectoryPath": art,
        "toolCall": {"id": "call_canceled", "name": "run_command", "args": {"CommandLine": "psql -c 'SELECT 1'"}}
    })
    .to_string();
    assert!(xr(&h, &["hook", "pre", "--agent", "agy"], Some(&pre)).status.success());
    assert!(h.join("run/a/call_canceled").exists());

    fs::write(&step_out, "Command was terminated by signal or canceled.\n\nNo output from the command.").unwrap();

    // xr gc가 killed로 마감하고 run/a 표식을 제거한다
    let gc_out = xr(&h, &["gc", "--json"], None);
    assert!(gc_out.status.success());
    let gc_json: Value = serde_json::from_slice(&gc_out.stdout).unwrap();
    assert_eq!(gc_json["data"]["canceled"].as_array().unwrap().len(), 1);
    assert!(!h.join("run/a/call_canceled").exists());

    let evs = events(&h);
    let killed = evs.iter().find(|e| e["type"] == "status" && e["state"] == "killed").unwrap();
    assert_eq!(killed["detail"], "canceled in agy (no post hook)");

    // Stop 훅에서도 동일하게 자동 마감된다
    let step_out2 = art.join(".system_generated/steps/12/output.txt");
    fs::create_dir_all(step_out2.parent().unwrap()).unwrap();
    let pre2 = serde_json::json!({
        "hookEventName": "PreToolUse", "conversationId": "conv-cancel", "rootConversationId": "conv-cancel",
        "cwd": h, "stepIdx": 12, "artifactDirectoryPath": art,
        "toolCall": {"id": "call_canceled_2", "name": "run_command", "args": {"CommandLine": "psql -c 'SELECT 2'"}}
    })
    .to_string();
    assert!(xr(&h, &["hook", "pre", "--agent", "agy"], Some(&pre2)).status.success());
    fs::write(&step_out2, "Command was terminated by signal or canceled.\n").unwrap();
    let stop = serde_json::json!({
        "hookEventName": "Stop", "conversationId": "conv-cancel", "rootConversationId": "conv-cancel", "cwd": h
    })
    .to_string();
    assert!(xr(&h, &["hook", "stop", "--agent", "agy"], Some(&stop)).status.success());
    assert!(!h.join("run/a/call_canceled_2").exists());
}
