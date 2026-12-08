//! xr: 에이전트가 실행한 명령의 메타정보(명령, 상태, 스크립트, 로그)를 기록한다.
//!
//! 기록은 날짜별 JSONL spool(`~/.xr/spool/YYYY-MM-DD.jsonl`)에 한 줄씩 덧붙인다.
//! parquet 정리와 조회는 `~/.xr/justfile`(duckdb)이 맡는다.
//! 저장 위치는 `XR_HOME`으로 바꿀 수 있다.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const SCHEMA: u64 = 1;
const MAX_SCRIPT_BYTES: u64 = 2 * 1024 * 1024;
const A_STALE_SECS: u64 = 24 * 3600;

#[derive(Parser)]
#[command(name = "xr", version, about = "에이전트 실행 메타정보 기록기")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Claude Code hook 입력(stdin JSON)을 기록한다. 항상 종료 코드 0
    Hook {
        /// pre | post | session-start
        phase: String,
    },
    /// B단계 실행 시작을 기록하고 "exec_id<TAB>로그경로"를 출력한다
    Begin {
        /// 감독 프로세스 pid (기본: 부모 프로세스)
        #[arg(long)]
        pid: Option<i32>,
        /// 로그 경로 (기본: ~/.xr/logs/<exec_id>.log)
        #[arg(long)]
        log: Option<PathBuf>,
        /// 실행 사유나 관문 설명
        #[arg(long)]
        detail: Option<String>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// B단계 실행 종료를 기록한다
    End {
        exec_id: String,
        /// succeeded | failed | killed
        #[arg(long)]
        state: String,
        #[arg(long)]
        exit_code: Option<i64>,
        #[arg(long)]
        detail: Option<String>,
    },
    /// stdin의 JSON 이벤트 하나를 그대로 spool에 덧붙인다(type 필수)
    Record,
    /// 실행 중 목록 (B단계 + 끝나지 않은 A단계)
    Ps {
        #[arg(long)]
        json: bool,
        /// 이 디렉터리 아래에서 실행된 것만
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// A단계(hook)도 보인다
        #[arg(long, short)]
        all: bool,
    },
    /// 실행 중인 B단계 개수 (statusline용)
    Count,
    /// exec_id의 로그 경로. latest = 가장 최근 B단계, pick = fzf로 고르기
    LogPath { target: String },
    /// lost·deleted 판정, 로그 상태 갱신, 오래된 로그 삭제
    Gc {
        #[arg(long, default_value_t = 30)]
        keep_days: u64,
        #[arg(long)]
        json: bool,
    },
    /// 저장소 디렉터리와 빈 placeholder를 만든다
    Init,
}

// ---------- 경로와 공통 ----------

fn root() -> PathBuf {
    if let Some(dir) = std::env::var_os("XR_HOME") {
        return PathBuf::from(dir);
    }
    home().join(".xr")
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn now_ts() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn ensure_dirs() -> Result<PathBuf> {
    let r = root();
    for sub in ["spool", "spool/done", "scripts", "env", "logs", "run/a", "run/b"] {
        let dir = r.join(sub);
        if !dir.is_dir() {
            fs::create_dir_all(&dir).with_context(|| format!("mkdir {}", dir.display()))?;
        }
    }
    let _ = fs::set_permissions(&r, std::os::unix::fs::PermissionsExt::from_mode(0o700));
    // duckdb glob이 비지 않도록 빈 파일을 둔다
    for placeholder in ["spool/_empty.jsonl", "scripts/_empty"] {
        let p = r.join(placeholder);
        if !p.exists() {
            File::create(&p)?;
        }
    }
    Ok(r)
}

/// 이벤트 한 줄을 spool에 덧붙인다. flock으로 줄이 섞이지 않게 한다.
fn append(mut event: Map<String, Value>) -> Result<()> {
    let r = ensure_dirs()?;
    event.insert("v".into(), json!(SCHEMA));
    event.entry("ts").or_insert_with(|| json!(now_ts()));
    let mut line = serde_json::to_vec(&Value::Object(event))?;
    line.push(b'\n');
    let path = r.join("spool").join(format!("{}.jsonl", today()));
    let mut file = OpenOptions::new().create(true).append(true).mode(0o600).open(&path)?;
    let fd = file.as_raw_fd();
    unsafe { libc::flock(fd, libc::LOCK_EX) };
    let result = file.write_all(&line);
    unsafe { libc::flock(fd, libc::LOCK_UN) };
    result.with_context(|| format!("write {}", path.display()))
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc != 0 {
        return "unknown".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn username() -> String {
    std::env::var("USER").unwrap_or_else(|_| "unknown".into())
}

fn agent_name() -> &'static str {
    if std::env::var_os("CLAUDE_CODE_SESSION_ID").is_some() || std::env::var_os("CLAUDECODE").is_some() {
        "claude"
    } else if std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("CODEX_")) {
        "codex"
    } else {
        "human"
    }
}

fn pid_alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) == 0 || *libc::__error() == libc::EPERM }
}

/// 프로세스 시작 시각(ps lstart). PID 재사용을 구분하는 데 쓴다.
fn pid_start(pid: i32) -> Option<String> {
    let out = Command::new("/bin/ps").args(["-o", "lstart=", "-p", &pid.to_string()]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

// ---------- environ ----------

fn secret_key() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(token|secret|passw|private|credential|auth|cookie|key|session_?id|signature)").unwrap())
}

fn secret_value() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(ghp_|gho_|ghs_|github_pat_|sk-|xox[abprs]-|AKIA|ASIA|eyJ)").unwrap())
}

fn url_password() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(://[^/\s:@]+:)[^@\s]+@").unwrap())
}

fn mask_value(key: &str, value: &str) -> String {
    // 세션 ID는 조인 키라 남긴다
    if key == "CLAUDE_CODE_SESSION_ID" {
        return value.to_string();
    }
    if secret_key().is_match(key) || secret_value().is_match(value) {
        return "***".into();
    }
    url_password().replace_all(value, "${1}***@").into_owned()
}

/// 현재 프로세스 환경을 기록한다. 같은 환경은 한 번만 저장하고 해시를 돌려준다.
fn record_environ() -> Result<String> {
    let mut all: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        all.insert(k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned());
    }
    let mut raw = Vec::new();
    for (k, v) in &all {
        raw.extend_from_slice(k.as_bytes());
        raw.push(b'=');
        raw.extend_from_slice(v.as_bytes());
        raw.push(0);
    }
    let sha = sha256_hex(&raw);
    let marker = ensure_dirs()?.join("env").join(&sha);
    if !marker.exists() {
        let masked: Map<String, Value> = all.iter().map(|(k, v)| (k.clone(), json!(mask_value(k, v)))).collect();
        append(obj(json!({"type": "env", "sha256": sha, "environ": masked})))?;
        File::create(&marker)?;
    }
    Ok(sha)
}

// ---------- 스크립트 감지 ----------

struct Found {
    path: Option<String>,
    interpreter: Option<String>,
    kind: &'static str,
    content: Vec<u8>,
}

const INTERPRETERS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "fish", "python", "python3", "node", "deno", "bun", "ruby", "perl", "awk",
    "gawk", "lua", "Rscript", "osascript", "jq", "sqlite3", "duckdb", "uv", "just", "source", ".",
];
const SCRIPT_EXT: &[&str] = &[
    "sh", "bash", "zsh", "py", "js", "mjs", "cjs", "ts", "rb", "pl", "awk", "sql", "jq", "lua", "r", "R", "applescript", "just",
];

fn heredoc_start() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"<<-?\s*(?:'([A-Za-z_][A-Za-z0-9_]*)'|"([A-Za-z_][A-Za-z0-9_]*)"|\\?([A-Za-z_][A-Za-z0-9_]*))"#).unwrap())
}

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// 셸 명령을 대략 단어로 나눈다. 따옴표 안의 공백은 유지하고, 연산자에서 끊는다.
fn words(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n)
                    }
                }
                c if c.is_whitespace() || ";|&()<>`".contains(c) => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                    if ";|&\n".contains(c) {
                        out.push(";".into());
                    }
                }
                _ => cur.push(c),
            },
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn resolve(word: &str, cwd: &Path) -> PathBuf {
    let expanded = if let Some(rest) = word.strip_prefix("~/") { home().join(rest) } else { PathBuf::from(word) };
    if expanded.is_absolute() { expanded } else { cwd.join(expanded) }
}

/// 텍스트 스크립트 파일이면 내용을 돌려준다.
fn read_script_file(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SCRIPT_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return None;
    }
    Some(bytes)
}

fn has_script_ext(word: &str) -> bool {
    Path::new(word).extension().and_then(|e| e.to_str()).is_some_and(|e| SCRIPT_EXT.contains(&e))
}

/// 명령 문자열에서 heredoc과 스크립트 파일 실행을 찾는다.
fn detect(cmd: &str, cwd: &Path, out: &mut Vec<Found>) {
    // heredoc
    let lines: Vec<&str> = cmd.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(cap) = heredoc_start().captures(line) {
            let tag = cap.get(1).or(cap.get(2)).or(cap.get(3)).unwrap().as_str();
            let head = line[..cap.get(0).unwrap().start()].trim();
            // 같은 줄의 마지막 명령 구간의 첫 단어 (예: `cd x && python3 - <<EOF` → python3)
            let ws = words(head);
            let last_segment = ws.split(|w| w == ";").rfind(|s| !s.is_empty()).unwrap_or(&[]);
            let interp = last_segment.first().cloned();
            let mut body = Vec::new();
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim() != tag {
                body.push(lines[j]);
                j += 1;
            }
            if j < lines.len() {
                out.push(Found {
                    path: None,
                    interpreter: interp.map(|w| base(&w).to_string()),
                    kind: "heredoc",
                    content: (body.join("\n") + "\n").into_bytes(),
                });
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    // 파일 실행
    let ws = words(cmd);
    let mut segment_start = true;
    let mut prev_interp: Option<String> = None;
    for w in &ws {
        if w == ";" {
            segment_start = true;
            prev_interp = None;
            continue;
        }
        let b = base(w);
        let is_interp = INTERPRETERS.contains(&b) || b.starts_with("python3.");
        let candidate = !w.starts_with('-')
            && !w.contains('=')
            && (has_script_ext(w) || prev_interp.is_some() || (segment_start && (w.starts_with("./") || w.starts_with('/') || w.starts_with("~/"))));
        if candidate && !is_interp {
            let path = resolve(w, cwd);
            if let Some(content) = read_script_file(&path) {
                let canonical = fs::canonicalize(&path).unwrap_or(path);
                out.push(Found {
                    path: Some(canonical.to_string_lossy().into_owned()),
                    interpreter: prev_interp.clone(),
                    kind: "file",
                    content,
                });
            }
        }
        if is_interp {
            prev_interp = Some(b.to_string());
        } else if !w.starts_with('-') && !(prev_interp.as_deref() == Some("uv") && w == "run") {
            prev_interp = None;
        }
        segment_start = false;
    }
}

/// B단계 argv: `-c` 인라인 코드와 argv[0] 스크립트까지 본다.
fn detect_argv(argv: &[String], cwd: &Path, out: &mut Vec<Found>) {
    if argv.is_empty() {
        return;
    }
    let b = base(&argv[0]).to_string();
    if let Some(pos) = argv.iter().position(|a| a == "-c")
        && INTERPRETERS.contains(&b.as_str())
        && let Some(code) = argv.get(pos + 1)
    {
        out.push(Found { path: None, interpreter: Some(b.clone()), kind: "inline", content: code.clone().into_bytes() });
        detect(code, cwd, out);
        return;
    }
    if !INTERPRETERS.contains(&b.as_str()) && argv[0].contains('/') {
        let path = resolve(&argv[0], cwd);
        if let Some(content) = read_script_file(&path) {
            let canonical = fs::canonicalize(&path).unwrap_or(path);
            out.push(Found { path: Some(canonical.to_string_lossy().into_owned()), interpreter: None, kind: "file", content });
        }
    }
    detect(&shell_join(argv), cwd, out);
}

fn record_scripts(exec_id: &str, found: Vec<Found>) -> Result<()> {
    let r = ensure_dirs()?;
    let mut seen = HashSet::new();
    for f in found {
        let sha = sha256_hex(&f.content);
        if !seen.insert((sha.clone(), f.path.clone())) {
            continue;
        }
        let store = r.join("scripts").join(&sha);
        if !store.exists() {
            let mut file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&store)?;
            file.write_all(&f.content)?;
            append(obj(json!({"type": "script", "sha256": sha, "size": f.content.len(), "first_path": f.path})))?;
        }
        append(obj(json!({
            "type": "exec_script", "exec_id": exec_id, "sha256": sha,
            "path": f.path, "interpreter": f.interpreter, "kind": f.kind,
        })))?;
    }
    Ok(())
}

fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+~".contains(c)) {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------- 명령 ----------

fn read_stdin_json() -> Result<Value> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(serde_json::from_str(&buf)?)
}

fn hook(phase: &str) -> Result<()> {
    let payload = read_stdin_json()?;
    match phase {
        "pre" => hook_pre(&payload),
        "post" => hook_post(&payload),
        "session-start" => hook_session_start(&payload),
        _ => bail!("알 수 없는 hook 단계: {phase}"),
    }
}

fn hook_pre(p: &Value) -> Result<()> {
    if p["tool_name"] != "Bash" {
        return Ok(());
    }
    let command = p["tool_input"]["command"].as_str().unwrap_or_default();
    let tool_use_id = p["tool_use_id"].as_str().unwrap_or_default();
    let cwd = p["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let exec_id = new_id();
    let r = ensure_dirs()?;
    let started = now_ts();
    let claude_pid = std::env::var("CLAUDE_PID").ok().and_then(|v| v.parse::<i32>().ok());
    if !tool_use_id.is_empty() {
        let entry = json!({
            "exec_id": exec_id, "tier": "A", "tool_use_id": tool_use_id, "session_id": p["session_id"],
            "started_at": started, "cwd": cwd, "command": command, "claude_pid": claude_pid,
        });
        fs::write(r.join("run/a").join(safe_name(tool_use_id)), serde_json::to_vec(&entry)?)?;
    }
    let env_sha = record_environ()?;
    append(obj(json!({
        "type": "command", "ts": started, "exec_id": exec_id, "tier": "A",
        "tool_use_id": tool_use_id, "session_id": p["session_id"], "agent": "claude",
        "host": hostname(), "user": username(), "uid": unsafe { libc::getuid() },
        "cwd": cwd, "command": command, "argv": Value::Null,
        "environ_sha256": env_sha, "environ_source": "hook",
        "pid": Value::Null, "pgid": Value::Null,
        "run_in_background": p["tool_input"]["run_in_background"].as_bool().unwrap_or(false),
        "description": p["tool_input"]["description"],
    })))?;
    append(obj(json!({"type": "status", "ts": started, "exec_id": exec_id, "state": "running"})))?;
    let mut found = Vec::new();
    detect(command, &cwd, &mut found);
    record_scripts(&exec_id, found)
}

fn exit_code_in(text: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)exit code[: ]+(\d+)").unwrap());
    re.captures(text)?.get(1)?.as_str().parse().ok()
}

fn hook_post(p: &Value) -> Result<()> {
    if p["tool_name"] != "Bash" {
        return Ok(());
    }
    let tool_use_id = p["tool_use_id"].as_str().unwrap_or_default();
    if tool_use_id.is_empty() {
        return Ok(());
    }
    let entry_path = ensure_dirs()?.join("run/a").join(safe_name(tool_use_id));
    let Ok(raw) = fs::read(&entry_path) else { return Ok(()) };
    let entry: Value = serde_json::from_slice(&raw).unwrap_or_default();
    let exec_id = entry["exec_id"].as_str().unwrap_or_default().to_string();
    let resp = &p["tool_response"];
    let failure = p["hook_event_name"] == "PostToolUseFailure";
    let (state, code, detail, bg) = if failure {
        let error = p["error"].as_str().unwrap_or_default();
        if p["is_interrupt"].as_bool().unwrap_or(false) {
            ("killed", None, Some("interrupted".to_string()), None)
        } else {
            ("failed", exit_code_in(error), Some(error.chars().take(300).collect()), None)
        }
    } else if let Some(id) = resp.get("backgroundTaskId").and_then(Value::as_str) {
        ("backgrounded", None, Some(format!("background task {id}")), Some(id.to_string()))
    } else if resp["interrupted"].as_bool().unwrap_or(false) {
        ("killed", None, Some("interrupted".to_string()), None)
    } else {
        ("succeeded", Some(0), None, None)
    };
    append(obj(json!({
        "type": "status", "exec_id": exec_id, "state": state, "exit_code": code, "detail": detail,
        "duration_ms": p["duration_ms"], "background_task_id": bg,
    })))?;
    let _ = fs::remove_file(entry_path);
    Ok(())
}

fn hook_session_start(p: &Value) -> Result<()> {
    let cwd = p["cwd"].as_str().map(PathBuf::from);
    let rows: Vec<Value> = running_b()?
        .into_iter()
        .filter(|e| e["alive"].as_bool().unwrap_or(false))
        .filter(|e| match &cwd {
            Some(c) => e["cwd"].as_str().is_some_and(|x| Path::new(x).starts_with(c)),
            None => true,
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    let mut text = String::from("이 디렉터리에서 xr이 기록한, 아직 실행 중인 작업 (로그: `xj tail <exec_id>`, 목록: `xj ps`):\n");
    for e in rows.iter().take(20) {
        text.push_str(&format!(
            "- {} 시작 {} pid {} 로그 {}\n  {}\n",
            e["exec_id"].as_str().unwrap_or("?"),
            e["started_at"].as_str().unwrap_or("?"),
            e["pid"],
            e["log"].as_str().unwrap_or("-"),
            truncate(e["command"].as_str().unwrap_or(""), 200)
        ));
    }
    let out = json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}});
    println!("{out}");
    Ok(())
}

fn safe_name(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

fn truncate(s: &str, n: usize) -> String {
    let flat: String = s.replace('\n', " ⏎ ");
    if flat.chars().count() <= n { flat } else { flat.chars().take(n).collect::<String>() + "…" }
}

fn begin(pid: Option<i32>, log: Option<PathBuf>, detail: Option<String>, argv: Vec<String>) -> Result<()> {
    let r = ensure_dirs()?;
    let exec_id = new_id();
    let pid = pid.unwrap_or_else(|| unsafe { libc::getppid() });
    let pgid = unsafe { libc::getpgid(pid) };
    let cwd = std::env::current_dir()?;
    let log = match log {
        Some(p) if p.is_absolute() => p,
        Some(p) => cwd.join(p),
        None => r.join("logs").join(format!("{exec_id}.log")),
    };
    let started = now_ts();
    let command = shell_join(&argv);
    let session = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    let entry = json!({
        "exec_id": exec_id, "tier": "B", "pid": pid, "pid_start": pid_start(pid), "cwd": cwd,
        "command": command, "log": log, "started_at": started, "session_id": session,
    });
    fs::write(r.join("run/b").join(format!("{exec_id}.json")), serde_json::to_vec(&entry)?)?;
    let env_sha = record_environ()?;
    append(obj(json!({
        "type": "command", "ts": started, "exec_id": exec_id, "tier": "B",
        "tool_use_id": Value::Null, "session_id": session, "agent": agent_name(),
        "host": hostname(), "user": username(), "uid": unsafe { libc::getuid() },
        "cwd": cwd, "command": command, "argv": argv,
        "environ_sha256": env_sha, "environ_source": "process",
        "pid": pid, "pgid": pgid, "run_in_background": false, "description": detail,
    })))?;
    append(obj(json!({"type": "log", "ts": started, "exec_id": exec_id, "path": log, "stream": "combined"})))?;
    append(obj(json!({"type": "status", "ts": started, "exec_id": exec_id, "state": "running", "detail": detail})))?;
    let mut found = Vec::new();
    detect_argv(&argv, &cwd, &mut found);
    record_scripts(&exec_id, found)?;
    println!("{exec_id}\t{}", log.display());
    Ok(())
}

fn end(exec_id: &str, state: &str, exit_code: Option<i64>, detail: Option<String>) -> Result<()> {
    if !["succeeded", "failed", "killed"].contains(&state) {
        bail!("state는 succeeded | failed | killed 가운데 하나다");
    }
    append(obj(json!({"type": "status", "exec_id": exec_id, "state": state, "exit_code": exit_code, "detail": detail})))?;
    let _ = fs::remove_file(ensure_dirs()?.join("run/b").join(format!("{}.json", safe_name(exec_id))));
    Ok(())
}

fn record() -> Result<()> {
    let event = obj(read_stdin_json()?);
    if !event.get("type").is_some_and(Value::is_string) {
        bail!("type 문자열이 필요하다");
    }
    append(event)
}

fn read_entries(dir: &Path) -> Vec<(PathBuf, Value)> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(PathBuf, Value)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let v: Value = serde_json::from_slice(&fs::read(&p).ok()?).ok()?;
            Some((p, v))
        })
        .collect();
    out.sort_by(|a, b| a.1["started_at"].as_str().cmp(&b.1["started_at"].as_str()));
    out
}

fn b_alive(e: &Value) -> bool {
    let pid = e["pid"].as_i64().unwrap_or(0) as i32;
    pid_alive(pid) && (e["pid_start"].is_null() || pid_start(pid).as_deref() == e["pid_start"].as_str())
}

fn running_b() -> Result<Vec<Value>> {
    let r = ensure_dirs()?;
    Ok(read_entries(&r.join("run/b"))
        .into_iter()
        .map(|(_, mut e)| {
            let alive = b_alive(&e);
            e["alive"] = json!(alive);
            e
        })
        .collect())
}

fn elapsed(started: &str) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(started) else { return "?".into() };
    let secs = (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn ps(as_json: bool, cwd: Option<PathBuf>, all: bool) -> Result<()> {
    let r = ensure_dirs()?;
    let mut rows = running_b()?;
    if all {
        for (_, mut e) in read_entries(&r.join("run/a")) {
            let pid = e["claude_pid"].as_i64().unwrap_or(0) as i32;
            e["alive"] = json!(pid == 0 || pid_alive(pid));
            rows.push(e);
        }
    }
    if let Some(c) = cwd {
        let c = fs::canonicalize(&c).unwrap_or(c);
        rows.retain(|e| e["cwd"].as_str().is_some_and(|x| Path::new(x).starts_with(&c)));
    }
    if as_json {
        println!("{}", json!({"ok": true, "schema_version": SCHEMA, "data": rows}));
        return Ok(());
    }
    if rows.is_empty() {
        println!("실행 중인 작업 없음");
        return Ok(());
    }
    println!("{:<26} {:<4} {:<6} {:>8}  {:<40} COMMAND", "EXEC_ID", "TIER", "ALIVE", "ELAPSED", "CWD");
    for e in &rows {
        let cwd = e["cwd"].as_str().unwrap_or("").replace(&home().to_string_lossy().into_owned(), "~");
        println!(
            "{:<26} {:<4} {:<6} {:>8}  {:<40} {}",
            e["exec_id"].as_str().unwrap_or("?"),
            e["tier"].as_str().unwrap_or("?"),
            if e["alive"].as_bool().unwrap_or(false) { "yes" } else { "NO" },
            elapsed(e["started_at"].as_str().unwrap_or("")),
            truncate(&cwd, 40),
            truncate(e["command"].as_str().unwrap_or(""), 80)
        );
        if let Some(log) = e["log"].as_str() {
            println!("{:<26} log {log}", "");
        }
    }
    Ok(())
}

fn count() -> Result<()> {
    println!("{}", running_b()?.iter().filter(|e| e["alive"].as_bool().unwrap_or(false)).count());
    Ok(())
}

/// spool(정리 전·후 모두)에서 type이 같은 이벤트를 모두 읽는다.
fn spool_events(kind: &str) -> Result<Vec<Value>> {
    let r = ensure_dirs()?;
    let mut files = Vec::new();
    for dir in [r.join("spool/done"), r.join("spool")] {
        if let Ok(rd) = fs::read_dir(&dir) {
            files.extend(rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jsonl")));
        }
    }
    files.sort_by_key(|p| p.file_name().map(|n| n.to_os_string()));
    let needle = format!("\"type\":\"{kind}\"");
    let mut out = Vec::new();
    for f in files {
        let text = fs::read_to_string(&f).unwrap_or_default();
        for line in text.lines().filter(|l| l.contains(&needle)) {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                out.push(v);
            }
        }
    }
    Ok(out)
}

fn log_path(target: &str) -> Result<()> {
    let r = ensure_dirs()?;
    if target == "latest" {
        let running = running_b()?;
        if let Some(e) = running.iter().rev().find(|e| e["alive"].as_bool().unwrap_or(false)) {
            println!("{}", e["log"].as_str().unwrap_or_default());
            return Ok(());
        }
        let logs = spool_events("log")?;
        let last = logs.last().context("기록된 로그가 없다")?;
        println!("{}", last["path"].as_str().unwrap_or_default());
        return Ok(());
    }
    let entry = r.join("run/b").join(format!("{}.json", safe_name(target)));
    if let Ok(raw) = fs::read(&entry) {
        let v: Value = serde_json::from_slice(&raw)?;
        println!("{}", v["log"].as_str().unwrap_or_default());
        return Ok(());
    }
    let logs = spool_events("log")?;
    let hit = logs.iter().rev().find(|l| l["exec_id"].as_str() == Some(target)).context("그 exec_id의 로그 기록이 없다")?;
    println!("{}", hit["path"].as_str().unwrap_or_default());
    Ok(())
}

fn gc(keep_days: u64, as_json: bool) -> Result<()> {
    let r = ensure_dirs()?;
    let mut report = Map::new();
    // 1. B단계: 감독 프로세스가 사라졌는데 종료 이벤트가 없으면 lost
    let mut lost = Vec::new();
    for (path, e) in read_entries(&r.join("run/b")) {
        if !b_alive(&e) {
            let id = e["exec_id"].as_str().unwrap_or_default().to_string();
            append(obj(json!({"type": "status", "exec_id": id, "state": "lost",
                "detail": format!("supervisor pid {} gone without end event", e["pid"])})))?;
            let _ = fs::remove_file(path);
            lost.push(id);
        }
    }
    // 2. A단계: Claude 프로세스가 사라졌거나 24시간이 지나도 종료 이벤트가 없으면 lost
    for (path, e) in read_entries(&r.join("run/a")) {
        let pid = e["claude_pid"].as_i64().unwrap_or(0) as i32;
        let age = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
        let gone = (pid > 0 && !pid_alive(pid)) || age > Duration::from_secs(A_STALE_SECS);
        if gone {
            let id = e["exec_id"].as_str().unwrap_or_default().to_string();
            append(obj(json!({"type": "status", "exec_id": id, "state": "lost",
                "detail": if pid > 0 && !pid_alive(pid) { format!("claude pid {pid} gone without post hook") } else { "no post hook within 24h".to_string() }})))?;
            let _ = fs::remove_file(path);
            lost.push(id);
        }
    }
    report.insert("lost".into(), json!(lost));
    // 3. 보존 기간이 지난 기본 위치 로그 삭제
    let mut removed = Vec::new();
    let keep = Duration::from_secs(keep_days * 86400);
    let running: HashSet<String> = read_entries(&r.join("run/b")).into_iter().filter_map(|(_, e)| e["log"].as_str().map(String::from)).collect();
    if let Ok(rd) = fs::read_dir(r.join("logs")) {
        for entry in rd.flatten() {
            let p = entry.path();
            let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|d| d > keep);
            if old && !running.contains(&p.to_string_lossy().into_owned()) && fs::remove_file(&p).is_ok() {
                removed.push(p.to_string_lossy().into_owned());
            }
        }
    }
    report.insert("removed_logs".into(), json!(removed));
    // 4. 로그 상태 갱신과 deleted 판정 (바뀐 것만 기록)
    let stat_path = r.join("run/logstat.json");
    let mut last: HashMap<String, Value> = fs::read(&stat_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut deleted = Vec::new();
    let mut updated = 0;
    for l in spool_events("log")? {
        let (Some(id), Some(path)) = (l["exec_id"].as_str(), l["path"].as_str()) else { continue };
        let meta = fs::metadata(path).ok();
        let now = json!({
            "exists": meta.is_some(),
            "bytes": meta.as_ref().map(|m| m.len()),
            "mtime": meta.as_ref().and_then(|m| m.modified().ok()).map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
        });
        let key = format!("{id}\t{path}");
        if last.get(&key) == Some(&now) {
            continue;
        }
        let was_present = last.get(&key).is_none_or(|v| v["exists"].as_bool().unwrap_or(true));
        let mut ev = obj(json!({"type": "log_stat", "exec_id": id, "path": path}));
        ev.extend(obj(now.clone()));
        append(ev)?;
        updated += 1;
        if meta.is_none() && was_present {
            append(obj(json!({"type": "status", "exec_id": id, "state": "deleted", "detail": format!("log missing: {path}")})))?;
            deleted.push(id.to_string());
        }
        last.insert(key, now);
    }
    fs::write(&stat_path, serde_json::to_vec(&last)?)?;
    report.insert("deleted".into(), json!(deleted));
    report.insert("log_stats_updated".into(), json!(updated));
    if as_json {
        println!("{}", json!({"ok": true, "schema_version": SCHEMA, "data": report}));
    } else {
        for (k, v) in &report {
            match v {
                Value::Array(a) => println!("{k}: {}", a.len()),
                other => println!("{k}: {other}"),
            }
        }
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let is_hook = matches!(cli.cmd, Cmd::Hook { .. });
    let result = match cli.cmd {
        Cmd::Hook { phase } => hook(&phase),
        Cmd::Begin { pid, log, detail, argv } => begin(pid, log, detail, argv),
        Cmd::End { exec_id, state, exit_code, detail } => end(&exec_id, &state, exit_code, detail),
        Cmd::Record => record(),
        Cmd::Ps { json, cwd, all } => ps(json, cwd, all),
        Cmd::Count => count(),
        Cmd::LogPath { target } => log_path(&target),
        Cmd::Gc { keep_days, json } => gc(keep_days, json),
        Cmd::Init => ensure_dirs().map(|r| println!("{}", r.display())),
    };
    if let Err(err) = result {
        if is_hook {
            // hook은 세션을 막지 않는다: 오류는 파일에만 남긴다
            let path = root().join("hook-errors.log");
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{} {err:#}", now_ts());
            }
            std::process::exit(0);
        }
        eprintln!("xr: {err:#}");
        std::process::exit(1);
    }
}
