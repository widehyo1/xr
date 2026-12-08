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
    /// exec_id의 로그 경로. latest = 이 세션(없으면 현재 디렉터리 아래)에서 가장 늦게 시작한 B단계
    LogPath {
        target: String,
        /// latest를 세션·디렉터리로 거르지 않고 전체에서 고른다
        #[arg(long)]
        all: bool,
    },
    /// lost·deleted 판정, 로그 상태 갱신, 오래된 로그 삭제
    Gc {
        #[arg(long, default_value_t = 30)]
        keep_days: u64,
        #[arg(long)]
        json: bool,
    },
    /// 명령을 감독하며 실행한다: 로그 파일, 전체 상한, 프로세스 그룹 정리, 시작·종료 기록
    Run {
        /// 전체 상한(초). 넘으면 프로세스 그룹을 종료하고 124로 끝난다
        #[arg(long)]
        limit: Option<f64>,
        /// SIGTERM 뒤 SIGKILL까지 기다리는 시간(초)
        #[arg(long, default_value_t = 10.0)]
        grace: f64,
        /// 로그 경로 (기본: ~/.xr/logs/<exec_id>.log). 이미 있으면 거부한다
        #[arg(long)]
        log: Option<PathBuf>,
        /// 실행 사유
        #[arg(long)]
        detail: Option<String>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Claude Code settings.json에 xr hook을 등록·해제·점검한다
    Hooks {
        /// install | uninstall | status
        action: String,
        /// 설정 파일 (기본: ~/.claude/settings.json)
        #[arg(long)]
        settings: Option<PathBuf>,
        /// hook이 부를 xr 경로 (기본: 지금 실행 중인 xr)
        #[arg(long)]
        bin: Option<PathBuf>,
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
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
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
    let pid = pid.unwrap_or_else(|| unsafe { libc::getppid() });
    let (exec_id, log) = begin_inner(pid, log, detail, &argv)?;
    println!("{exec_id}\t{}", log.display());
    Ok(())
}

/// B단계 시작 기록. 감독 프로세스 pid를 registry에 남긴다. (exec_id, 로그 경로)
fn begin_inner(pid: i32, log: Option<PathBuf>, detail: Option<String>, argv: &[String]) -> Result<(String, PathBuf)> {
    let r = ensure_dirs()?;
    let exec_id = new_id();
    let pgid = unsafe { libc::getpgid(pid) };
    let cwd = std::env::current_dir()?;
    let log = match log {
        Some(p) if p.is_absolute() => p,
        Some(p) => cwd.join(p),
        None => r.join("logs").join(format!("{exec_id}.log")),
    };
    let started = now_ts();
    let command = shell_join(argv);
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
    detect_argv(argv, &cwd, &mut found);
    record_scripts(&exec_id, found)?;
    Ok((exec_id, log))
}

// ---------- xr run: 이식 가능한 감독 실행 ----------

static CAUGHT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    CAUGHT.store(sig, std::sync::atomic::Ordering::SeqCst);
}

fn group_alive(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, 0) == 0 }
}

/// 프로세스 그룹에 SIGTERM, grace 뒤에도 남으면 SIGKILL.
fn stop_group(pgid: i32, grace: Duration) {
    if !group_alive(pgid) {
        return;
    }
    unsafe { libc::kill(-pgid, libc::SIGTERM) };
    let until = SystemTime::now() + grace;
    while group_alive(pgid) && SystemTime::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    if group_alive(pgid) {
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
}

fn run(limit: Option<f64>, grace: f64, log: Option<PathBuf>, detail: Option<String>, argv: Vec<String>) -> Result<i32> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    if let Some(l) = limit
        && !(l > 0.0 && l.is_finite())
    {
        bail!("--limit는 0보다 큰 초 단위 값이다");
    }
    if let Some(p) = &log
        && p.exists()
    {
        bail!("로그가 이미 있다: {}", p.display());
    }
    let me = std::process::id() as i32;
    let (exec_id, log) = begin_inner(me, log, detail, &argv)?;
    let file = OpenOptions::new().create_new(true).append(true).mode(0o600).open(&log);
    let file = match file {
        Ok(f) => f,
        Err(e) => {
            end(&exec_id, "failed", Some(2), Some(format!("log open failed: {e}")))?;
            bail!("로그를 만들 수 없다 {}: {e}", log.display());
        }
    };
    eprintln!("xr: exec_id={exec_id} log={}", log.display());
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
    // macOS: 실행 중 잠자기 방지 (있을 때만)
    let awake = Path::new("/usr/bin/caffeinate")
        .exists()
        .then(|| Command::new("/usr/bin/caffeinate").args(["-i", "-w", &me.to_string()]).spawn().ok())
        .flatten();
    let started = SystemTime::now();
    let spawned = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file)
        .env("XR_EXEC_ID", &exec_id)
        .process_group(0)
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            end(&exec_id, "failed", Some(127), Some(format!("not started: {e}")))?;
            eprintln!("xr: 실행 실패: {e}");
            return Ok(127);
        }
    };
    let pgid = child.id() as i32;
    let grace = Duration::from_secs_f64(grace.max(0.0));
    let (code, state, detail) = loop {
        let sig = CAUGHT.load(std::sync::atomic::Ordering::SeqCst);
        if sig != 0 {
            stop_group(pgid, grace);
            let _ = child.wait();
            break (128 + sig, "killed", format!("signal {sig}"));
        }
        if let Some(status) = child.try_wait()? {
            stop_group(pgid, grace); // 남은 자식 정리
            let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
            break (code, if code == 0 { "succeeded" } else { "failed" }, "exited".to_string());
        }
        if limit.is_some_and(|l| started.elapsed().unwrap_or_default().as_secs_f64() >= l) {
            stop_group(pgid, grace);
            let _ = child.wait();
            break (124, "killed", "time limit".to_string());
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    if let Some(mut a) = awake {
        let _ = a.kill();
        let _ = a.wait();
    }
    end(&exec_id, state, Some(code as i64), Some(detail.clone()))?;
    eprintln!(
        "xr: {state} ({detail}) code={code} elapsed={:.1}s log={}",
        started.elapsed().unwrap_or_default().as_secs_f64(),
        log.display()
    );
    Ok(code)
}

// ---------- xr hooks: Claude Code 설정 등록 ----------

const HOOKS: &[(&str, Option<&str>, &str)] = &[
    ("PreToolUse", Some("Bash"), "hook pre"),
    ("PostToolUse", Some("Bash"), "hook post"),
    ("PostToolUseFailure", Some("Bash"), "hook post"),
    ("SessionStart", None, "hook session-start"),
];

fn is_xr_hook(entry: &Value, phase: &str) -> bool {
    entry["hooks"].as_array().is_some_and(|hs| {
        hs.iter().any(|h| {
            h["command"].as_str().is_some_and(|c| {
                let mut parts = c.split_whitespace();
                parts.next().is_some_and(|b| base(b) == "xr") && parts.collect::<Vec<_>>().join(" ") == phase
            })
        })
    })
}

fn hooks(action: &str, settings: Option<PathBuf>, bin: Option<PathBuf>) -> Result<i32> {
    let path = settings.unwrap_or_else(|| home().join(".claude/settings.json"));
    let bin = match bin {
        Some(b) => b,
        None => std::env::current_exe()?,
    };
    let mut doc: Value = match fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("JSON 파싱 실패: {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e.into()),
    };
    let present = |doc: &Value, ev: &str, phase: &str| {
        doc["hooks"][ev].as_array().is_some_and(|a| a.iter().any(|e| is_xr_hook(e, phase)))
    };
    match action {
        "status" => {
            let mut missing = 0;
            for (ev, _, phase) in HOOKS {
                let ok = present(&doc, ev, phase);
                missing += usize::from(!ok);
                println!("{} {ev:<20} xr {phase}", if ok { "ok     " } else { "missing" });
            }
            return Ok(i32::from(missing > 0));
        }
        "install" | "uninstall" => {}
        _ => bail!("action은 install | uninstall | status 가운데 하나다"),
    }
    if !doc.is_object() {
        bail!("{}의 최상위가 객체가 아니다", path.display());
    }
    let mut changed = 0;
    for (ev, matcher, phase) in HOOKS {
        let list = doc["hooks"][*ev].as_array().cloned().unwrap_or_default();
        let has = list.iter().any(|e| is_xr_hook(e, phase));
        let new_list: Vec<Value> = if action == "install" {
            if has {
                continue;
            }
            let mut entry = json!({"hooks": [{"type": "command", "command": format!("{} {phase}", bin.display()), "timeout": 5}]});
            if let Some(m) = matcher {
                entry["matcher"] = json!(m);
            }
            list.into_iter().chain([entry]).collect()
        } else {
            if !has {
                continue;
            }
            list.into_iter().filter(|e| !is_xr_hook(e, phase)).collect()
        };
        if doc.get("hooks").is_none_or(|h| !h.is_object()) {
            doc["hooks"] = json!({});
        }
        doc["hooks"][*ev] = Value::Array(new_list);
        changed += 1;
        println!("{action} {ev} → {} {phase}", bin.display());
    }
    if changed == 0 {
        println!("변경 없음: {}", path.display());
        return Ok(0);
    }
    if path.exists() {
        let backup = path.with_extension(format!("json.bak-xr-{}", chrono::Local::now().format("%Y%m%d%H%M%S")));
        fs::copy(&path, &backup)?;
        println!("백업: {}", backup.display());
    } else if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.xr-tmp");
    let mut bytes = serde_json::to_vec_pretty(&doc)?;
    bytes.push(b'\n');
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &path)?;
    Ok(0)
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

/// latest의 대상: 호출한 세션(CLAUDE_CODE_SESSION_ID)이 있으면 그 세션의 B단계,
/// 없으면 현재 디렉터리와 그 아래에서 실행된 B단계 중 가장 늦게 시작한 것. 실행 중 여부는 보지 않는다.
fn latest_log(all: bool) -> Result<(String, String)> {
    let session = std::env::var("CLAUDE_CODE_SESSION_ID").ok().filter(|s| !s.is_empty());
    let cwd = std::env::current_dir()?;
    let mut owner: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    for c in spool_events("command")? {
        if let Some(id) = c["exec_id"].as_str() {
            owner.insert(id.to_string(), (c["session_id"].as_str().map(String::from), c["cwd"].as_str().map(String::from)));
        }
    }
    let matches = |id: &str| -> bool {
        if all {
            return true;
        }
        let Some((sid, dir)) = owner.get(id) else { return false };
        match &session {
            Some(s) => sid.as_deref() == Some(s.as_str()),
            None => dir.as_deref().is_some_and(|d| Path::new(d).starts_with(&cwd)),
        }
    };
    let best = spool_events("log")?
        .into_iter()
        .filter(|l| l["exec_id"].as_str().is_some_and(&matches))
        .max_by(|a, b| a["ts"].as_str().cmp(&b["ts"].as_str()));
    let Some(l) = best else {
        let scope = match &session {
            Some(s) if !all => format!("세션 {s}"),
            _ if !all => format!("디렉터리 {}", cwd.display()),
            _ => "전체".to_string(),
        };
        bail!("{scope}에서 기록된 로그가 없다 (전체에서 고르려면 xr log-path latest --all)");
    };
    Ok((l["exec_id"].as_str().unwrap_or_default().to_string(), l["path"].as_str().unwrap_or_default().to_string()))
}

fn log_path(target: &str, all: bool) -> Result<()> {
    let r = ensure_dirs()?;
    if target == "latest" {
        let (exec_id, path) = latest_log(all)?;
        eprintln!("latest = {exec_id}");
        println!("{path}");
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
        Cmd::LogPath { target, all } => log_path(&target, all),
        Cmd::Gc { keep_days, json } => gc(keep_days, json),
        Cmd::Run { limit, grace, log, detail, argv } => run(limit, grace, log, detail, argv).map(|c| std::process::exit(c)),
        Cmd::Hooks { action, settings, bin } => hooks(&action, settings, bin).map(|c| std::process::exit(c)),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_secret_keys_and_values() {
        assert_eq!(mask_value("GITHUB_TOKEN", "abc"), "***");
        assert_eq!(mask_value("AWS_SECRET_ACCESS_KEY", "abc"), "***");
        assert_eq!(mask_value("PLAIN", "ghp_abcdef"), "***");
        assert_eq!(mask_value("DATABASE_URL", "postgres://me:pw@host/db"), "postgres://me:***@host/db");
        assert_eq!(mask_value("HOME", "/Users/me"), "/Users/me");
        assert_eq!(mask_value("CLAUDE_CODE_SESSION_ID", "s-1"), "s-1");
    }

    #[test]
    fn splits_shell_words() {
        assert_eq!(words("a 'b c' && d|e"), ["a", "b c", ";", ";", "d", ";", "e"]);
        assert_eq!(words(r#"echo "x y" \; z"#), ["echo", "x y", ";", "z"]);
    }

    #[test]
    fn joins_argv_with_quotes() {
        assert_eq!(shell_join(&["sh".into(), "-c".into(), "echo 'hi'".into()]), r#"sh -c 'echo '\''hi'\'''"#);
    }

    #[test]
    fn parses_exit_code() {
        assert_eq!(exit_code_in("Exit code 2\nboom"), Some(2));
        assert_eq!(exit_code_in("nothing"), None);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xr-unit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_heredoc_and_script_files() {
        let dir = scratch("detect");
        fs::write(dir.join("job.py"), "print(1)\n").unwrap();
        fs::write(dir.join("run.sh"), "echo run\n").unwrap();
        let mut found = Vec::new();
        detect("cd x && python3 - <<'EOF'\nprint(2)\nEOF\npython3 job.py; bash ./run.sh --flag", &dir, &mut found);
        let kinds: Vec<_> = found.iter().map(|f| (f.kind, f.interpreter.clone())).collect();
        assert_eq!(kinds[0], ("heredoc", Some("python3".into())));
        assert_eq!(found[0].content, b"print(2)\n");
        assert!(found.iter().any(|f| f.kind == "file" && f.path.as_deref().is_some_and(|p| p.ends_with("job.py"))));
        assert!(found.iter().any(|f| f.kind == "file" && f.path.as_deref().is_some_and(|p| p.ends_with("run.sh"))));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn detects_inline_code_in_argv() {
        let dir = scratch("argv");
        let mut found = Vec::new();
        detect_argv(&["bash".into(), "-c".into(), "echo hi".into()], &dir, &mut found);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, "inline");
        assert_eq!(found[0].content, b"echo hi");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn recognizes_xr_hook_entries() {
        let e = json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "~/.cargo/bin/xr hook pre"}]});
        assert!(is_xr_hook(&e, "hook pre"));
        assert!(!is_xr_hook(&e, "hook post"));
        let other = json!({"hooks": [{"type": "command", "command": "jq -c . >> log"}]});
        assert!(!is_xr_hook(&other, "hook pre"));
    }
}
