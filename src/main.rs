//! xr: 에이전트가 실행한 명령의 메타정보(명령, 상태, 스크립트, 로그)를 기록한다.
//!
//! 기록은 날짜별 JSONL spool(`~/.xr/spool/YYYY-MM-DD.jsonl`)에 한 줄씩 덧붙인다.
//! parquet 정리와 조회는 `~/.xr/justfile`(duckdb)이 맡는다.
//! 저장 위치는 `XR_HOME`으로 바꿀 수 있다.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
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

const SCHEMA: u64 = 2;
const MAX_SCRIPT_BYTES: u64 = 2 * 1024 * 1024;
const A_STALE_SECS: u64 = 24 * 3600;
const TURN_STALE_SECS: u64 = 7 * 24 * 3600;
const NORM_MAX_CHARS: usize = 400;
const SCAN_HEAD_BYTES: usize = 32 * 1024;
const SCAN_TAIL_BYTES: usize = 16 * 1024;
/// 같은 실패 차단: 같은 서명 연속 횟수, 성공 없이 쌓인 실패 횟수 (my-cubrid-skills patrol_state.py의 구조)
const BREAKER_SAME: usize = 3;
const BREAKER_TOTAL: usize = 6;
const BREAKER_EXIT: i32 = 76;
/// xr watch: 로그에서 읽는 끝부분, 실행별로 기억하는 줄 모양 수, heartbeat가 오래됐다고 보는 시간
const WATCH_TAIL_BYTES: usize = 64 * 1024;
const WATCH_MAX_SHAPES: usize = 3000;
const WATCH_STALE_SECS: f64 = 300.0;

#[derive(Parser)]
#[command(name = "xr", version, about = "에이전트 실행 메타정보 기록기")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 에이전트(Claude Code, agy, Codex) hook 입력(stdin JSON)을 기록한다. 항상 종료 코드 0
    Hook {
        /// pre | post | session-start | prompt | stop
        phase: String,
        /// auto | claude | agy | codex
        #[arg(long, default_value = "auto")]
        agent: String,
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
        /// 감독자가 스스로 보는 진전 선언(예: "quiet-max=180"). "none: 이유"이거나 없으면 xr watch가 본다
        #[arg(long)]
        progress: Option<String>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// B단계 실행 종료를 기록한다
    End {
        exec_id: String,
        /// succeeded | failed | killed | stalled(진전 선언을 못 지켜 끝냄)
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
        /// 이 디렉터리 아래이거나 같은 git 저장소(worktree 포함)에서 실행된 것만
        #[arg(long)]
        here: Option<PathBuf>,
        /// A단계(hook)도 보인다. Claude 프로세스가 사라진 기록은 뺀다
        #[arg(long, short)]
        all: bool,
        /// -a에서 Claude 프로세스가 사라진 A단계 기록도 보인다 (xr gc가 lost로 정리한다)
        #[arg(long)]
        stale: bool,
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
    /// 로그가 있는 실행 하나를 골라 "exec_id<TAB>로그경로"를 출력한다. 여럿이면 후보를 출력하고 종료 코드 3
    ///
    /// TARGET: here(기본) = 여기서 실행 중인 것. 하나면 그것, 없으면 여기서 가장 늦게 시작한 것.
    /// latest = 여기서 가장 늦게 시작한 것. 그 밖에는 exec_id 또는 그 앞부분.
    /// "여기" = 호출한 세션의 실행, 없으면 디렉터리 아래이거나 같은 git 저장소(worktree 포함)에서 실행된 것.
    Select {
        #[arg(default_value = "here")]
        target: String,
        /// 기준 디렉터리 (기본: 현재 디렉터리)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// 고르지 않고 여기의 후보(실행 중 + 최근 끝난 것)를 출력한다
        #[arg(long)]
        list: bool,
        /// --list에서 끝난 실행을 몇 개까지 보일지
        #[arg(long, default_value_t = 15)]
        recent: usize,
    },
    /// 실행·스크립트·로그를 보는 읽기 전용 대시보드를 127.0.0.1에서 연다. 끝나지 않는다(Ctrl+C)
    Serve {
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// "여기"의 기준 디렉터리 (기본: 현재 디렉터리)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// 기본 보기 범위: b(B단계·백그라운드 로그만) | all(A단계 output_path 포함)
        #[arg(long, default_value = "b")]
        tier: String,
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
    /// 에이전트 설정 파일에 xr hook을 등록·해제·점검한다
    Hooks {
        /// install | uninstall | status
        action: String,
        /// 대상 에이전트: claude | agy | codex | all
        #[arg(long, default_value = "claude")]
        target: String,
        /// 설정 파일 (기본: 타깃별 기본 경로)
        #[arg(long)]
        settings: Option<PathBuf>,
        /// hook이 부를 xr 경로 (기본: 지금 실행 중인 xr)
        #[arg(long)]
        bin: Option<PathBuf>,
    },
    /// 같은 실패 차단: 이 디렉터리에서 같은 모양의 명령(B단계)이 같은 실패로 연속 3회, 또는 성공 없이 6회 실패했는지 본다
    ///
    /// 서명 = 정체 종류(stalled:…) | timeout(124) | 오류 분류(error_class) | exit:<코드>. 신호로 끝난 것과 lost는 세지 않는다.
    /// 성공하거나 --reset하면 0부터 다시 센다. --json 없이 막힌 경우 종료 코드 76.
    Breaker {
        #[arg(long)]
        json: bool,
        /// 횟수를 0으로 돌린다(사람이 풀 때). 이유를 남긴다
        #[arg(long)]
        reset: Option<String>,
        #[arg(long, default_value_t = 24)]
        window_hours: i64,
        /// 기준 디렉터리 (기본: 현재 디렉터리)
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// 실행 중인 B단계의 로그를 한 번 보고, 새 줄 모양이 오래 없는 실행을 알린다(주기 실행은 launchd가 맡는다)
    ///
    /// 진전 선언이 있는 실행(begin --progress, "none"은 제외)은 감독자가 보므로 건너뛴다. 알리고 기록만 하며 실행을 끝내지 않는다.
    Watch {
        /// 한 번 돌고 끝난다(지금은 이 방식뿐이다)
        #[arg(long)]
        once: bool,
        /// 새 줄 모양이 이 시간(초) 동안 없으면 알린다
        #[arg(long, default_value_t = 600.0)]
        threshold: f64,
        /// macOS 알림을 띄우지 않는다(기록만)
        #[arg(long)]
        no_notify: bool,
        #[arg(long)]
        json: bool,
    },
    /// 끝난 B단계 로그를 다시 재서 "같은 줄 모양이 가장 길게 이어진 구간"을 실행별로 보인다(기준값을 정할 때 쓴다)
    Stalls {
        #[arg(long, default_value_t = 7)]
        days: i64,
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
    for sub in ["spool", "spool/done", "scripts", "env", "logs", "run/a", "run/b", "run/turn", "run/warn"] {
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
    } else if std::env::var_os("ANTIGRAVITY_AGENT").is_some() || std::env::var_os("ANTIGRAVITY_CONVERSATION_ID").is_some() {
        "agy"
    } else if std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("CODEX_")) {
        "codex"
    } else {
        "human"
    }
}

fn current_session_id() -> Option<String> {
    for key in [
        "CLAUDE_CODE_SESSION_ID",
        "ANTIGRAVITY_ROOT_CONVERSATION_ID",
        "ANTIGRAVITY_CONVERSATION_ID",
        "CODEX_SESSION_ID",
        "CODEX_THREAD_ID",
    ] {
        if let Ok(v) = std::env::var(key)
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    None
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
    if matches!(
        key,
        "CLAUDE_CODE_SESSION_ID"
            | "ANTIGRAVITY_CONVERSATION_ID"
            | "ANTIGRAVITY_ROOT_CONVERSATION_ID"
            | "CODEX_SESSION_ID"
            | "CODEX_THREAD_ID"
    ) {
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
            // 같은 스크립트를 동시에 시작한 다른 실행이 먼저 만들었으면 그것을 쓴다
            match OpenOptions::new().create_new(true).write(true).mode(0o600).open(&store) {
                Ok(mut file) => {
                    file.write_all(&f.content)?;
                    append(obj(json!({"type": "script", "sha256": sha, "size": f.content.len(), "first_path": f.path})))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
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

// ---------- 계측: 명령 지문, 종료 코드 가림, 오류 분류, 작업 단위 ----------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word { text: String, quoted: bool },
    Op(&'static str),
}

/// heredoc 본문을 지운다. 본문은 실행마다 달라 지문을 흩뜨린다(내용은 exec_script에 따로 남는다).
fn strip_heredocs(cmd: &str) -> String {
    let lines: Vec<&str> = cmd.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(cap) = heredoc_start().captures(line) {
            let tag = cap.get(1).or(cap.get(2)).or(cap.get(3)).unwrap().as_str();
            if let Some(len) = lines[i + 1..].iter().position(|l| l.trim() == tag) {
                let m = cap.get(0).unwrap();
                out.push(format!("{}<<HEREDOC{}", &line[..m.start()], &line[m.end()..]));
                i += len + 2;
                continue;
            }
        }
        out.push(line.to_string());
        i += 1;
    }
    out.join("\n")
}

/// 셸 명령을 단어와 연산자(`;` `|` `||` `&&` `&`)로 나눈다. 따옴표와 `$( )` 안은 한 단어로 둔다.
fn lex(cmd: &str) -> Vec<Tok> {
    fn flush(out: &mut Vec<Tok>, cur: &mut String, started: &mut bool, quoted: &mut bool) {
        if *started {
            out.push(Tok::Word { text: std::mem::take(cur), quoted: *quoted });
        }
        *started = false;
        *quoted = false;
    }
    fn op(out: &mut Vec<Tok>, name: &'static str) {
        // 빈 구간을 만들지 않는다: 맨 앞이나 연산자 바로 뒤의 `;`는 버린다
        if name == ";" && !matches!(out.last(), Some(Tok::Word { .. })) {
            return;
        }
        out.push(Tok::Op(name));
    }
    let cs: Vec<char> = cmd.chars().collect();
    let (mut out, mut cur) = (Vec::new(), String::new());
    let (mut started, mut quoted, mut depth) = (false, false, 0usize);
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        let next = cs.get(i + 1).copied();
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' && next.is_some() {
                i += 1;
                cur.push(cs[i]);
            } else {
                cur.push(c);
            }
            i += 1;
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                started = true;
                quoted = true;
            }
            '\\' => {
                if let Some(n) = next {
                    i += 1;
                    if n != '\n' {
                        cur.push(n);
                        started = true;
                    }
                }
            }
            '$' if next == Some('(') => {
                depth += 1;
                cur.push_str("$(");
                started = true;
                i += 1;
            }
            '(' if depth > 0 => {
                depth += 1;
                cur.push(c);
            }
            ')' if depth > 0 => {
                depth -= 1;
                cur.push(c);
            }
            _ if depth > 0 => cur.push(c),
            '#' if !started => {
                while i + 1 < cs.len() && cs[i + 1] != '\n' {
                    i += 1;
                }
            }
            ' ' | '\t' | '(' | ')' => flush(&mut out, &mut cur, &mut started, &mut quoted),
            '\n' | ';' => {
                flush(&mut out, &mut cur, &mut started, &mut quoted);
                op(&mut out, ";");
            }
            '|' => {
                flush(&mut out, &mut cur, &mut started, &mut quoted);
                if next == Some('|') {
                    op(&mut out, "||");
                    i += 1;
                } else {
                    op(&mut out, "|");
                    if next == Some('&') {
                        i += 1;
                    }
                }
            }
            '&' if next == Some('&') => {
                flush(&mut out, &mut cur, &mut started, &mut quoted);
                op(&mut out, "&&");
                i += 1;
            }
            // 2>&1, >&2, &>file 같은 방향 전환은 단어의 일부다
            '&' if cur.ends_with('>') || cur.ends_with('<') || next == Some('>') => {
                cur.push(c);
                started = true;
            }
            '&' => {
                flush(&mut out, &mut cur, &mut started, &mut quoted);
                op(&mut out, "&");
            }
            _ => {
                cur.push(c);
                started = true;
            }
        }
        i += 1;
    }
    flush(&mut out, &mut cur, &mut started, &mut quoted);
    while matches!(out.last(), Some(Tok::Op(_))) {
        out.pop();
    }
    out
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

fn assignment_key(word: &str) -> Option<&str> {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"^([A-Za-z_][A-Za-z0-9_]*)=").captures(word).map(|c| c.get(1).unwrap().as_str())
}

/// 명령 이름 뒤의 단어를 자리표시자로 바꾼다. `bare`는 이 구간에서 그대로 남긴 맨 단어 수다.
fn classify_word(text: &str, quoted: bool, bare: &mut usize) -> String {
    static REDIRECT: OnceLock<Regex> = OnceLock::new();
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    static EXT: OnceLock<Regex> = OnceLock::new();
    static HEX: OnceLock<Regex> = OnceLock::new();
    static PLAIN: OnceLock<Regex> = OnceLock::new();
    if text == "<<HEREDOC" || text == "-" || text == "--" {
        return text.to_string();
    }
    if let Some(cap) = re(&REDIRECT, r"^(\d*(?:&>>?|>>?|<)(?:&\d+)?)(.*)$").captures(text) {
        let rest = cap.get(2).unwrap().as_str();
        return format!("{}{}", &cap[1], if rest.is_empty() { "" } else { "<path>" });
    }
    if text.starts_with('-') && text.len() > 1 {
        if re(&NUMBER, r"^-?\d+(\.\d+)?[A-Za-z%]{0,2}$").is_match(text) {
            return "<n>".into();
        }
        return match text.split_once('=') {
            Some((k, _)) => format!("{k}=<v>"),
            None if text.chars().count() <= 32 && !text.contains(char::is_whitespace) => text.to_string(),
            None => "<flag>".into(),
        };
    }
    if let Some(k) = assignment_key(text) {
        return format!("{k}=<v>");
    }
    if quoted {
        return "<str>".into();
    }
    if re(&NUMBER, r"^-?\d+(\.\d+)?[A-Za-z%]{0,2}$").is_match(text) {
        return "<n>".into();
    }
    if text.contains('$') || text.contains('`') {
        return "<var>".into();
    }
    if text.contains('/') || text.starts_with('~') || text.starts_with('.') || re(&EXT, r"\.[A-Za-z0-9]{1,6}$").is_match(text) {
        return "<path>".into();
    }
    let has_digit = text.chars().any(|c| c.is_ascii_digit());
    // 7자는 git 짧은 해시 길이다 (deploy.sh run 2a1f18c 와 run d6a8099 가 같은 모양이 되게)
    if (text.len() >= 7 && re(&HEX, r"^[0-9a-fA-F-]+$").is_match(text) && has_digit) || (text.len() >= 12 && has_digit) {
        return "<id>".into();
    }
    if *bare < 2 && text.len() <= 24 && re(&PLAIN, r"^[A-Za-z][A-Za-z0-9_:-]*$").is_match(text) {
        *bare += 1;
        return text.to_string();
    }
    "<arg>".into()
}

const SHELL_KEYWORDS: &[&str] = &["do", "then", "else", "elif", "time", "!", "{", "}", "if", "while", "until"];
const SETUP_COMMANDS: &[&str] = &["cd", "export", "source", ".", "set", "unset", "pushd", "popd", "setopt", "umask", "ulimit"];
const STATUS_ONLY: &[&str] = &["echo", "printf", "true", ":", "date"];
/// 출력을 읽기만 하는 명령: stdout의 오류 문구는 대개 읽은 내용이다.
/// 그래서 도구나 셸이 직접 낸 줄(`ls: …`, `zsh: …`, `Parse error …`)일 때만 오류로 본다.
const READERS: &[&str] = &["cat", "sed", "grep", "rg", "head", "tail", "less", "bat", "awk", "jq", "ls", "find", "git", "sqlite3", "duckdb", "wc", "cut", "sort", "diff"];

#[derive(Debug, Default, PartialEq)]
struct Norm {
    /// 경로·숫자·ID·문자열을 자리표시자로 바꾼 명령 모양
    norm: String,
    /// 준비 명령(cd, export …)을 건너뛴 첫 명령 이름
    head: String,
    /// 마지막 명령의 종료 코드가 가려졌나: 파이프 뒤 단계, `||` 뒤, 끝에 붙은 echo·true
    masked: bool,
}

fn normalize(cmd: &str) -> Norm {
    let toks = lex(&strip_heredocs(cmd));
    let mut text = String::new();
    let mut names: Vec<(Option<&'static str>, String)> = Vec::new();
    let mut before: Option<&'static str> = None;
    for seg in toks.split(|t| matches!(t, Tok::Op(_))) {
        // split은 연산자를 버리므로 구간 앞 연산자를 위치로 다시 찾는다
        let offset = seg.as_ptr() as usize - toks.as_ptr() as usize;
        let index = offset / std::mem::size_of::<Tok>();
        if index > 0
            && let Tok::Op(o) = &toks[index - 1]
        {
            before = Some(o);
        }
        let mut parts: Vec<String> = Vec::new();
        let (mut name, mut bare) = (None::<String>, 0usize);
        for t in seg {
            let Tok::Word { text: w, quoted } = t else { continue };
            if name.is_none() {
                if let (Some(k), false) = (assignment_key(w), SHELL_KEYWORDS.contains(&w.as_str())) {
                    parts.push(format!("{k}=<v>"));
                } else if SHELL_KEYWORDS.contains(&w.as_str()) {
                    parts.push(w.clone());
                } else {
                    let n = if w.contains('$') { "<var>".to_string() } else { base(w).to_string() };
                    parts.push(n.clone());
                    name = Some(n);
                }
                continue;
            }
            let p = classify_word(w, *quoted, &mut bare);
            // 같은 자리표시자가 이어지면 하나로 줄인다 (cat a b c → cat <path>+)
            match parts.last_mut() {
                Some(last) if p.starts_with('<') && p.ends_with('>') && (*last == p || *last == format!("{p}+")) => *last = format!("{p}+"),
                _ => parts.push(p),
            }
        }
        if parts.is_empty() {
            continue;
        }
        if !text.is_empty() {
            let o = before.unwrap_or(";");
            text.push_str(if o == ";" { "; " } else { " " });
            if o != ";" {
                text.push_str(o);
                text.push(' ');
            }
        }
        text.push_str(&parts.join(" "));
        if let Some(n) = name {
            names.push((before, n));
        }
    }
    let head = names.iter().map(|(_, n)| n).find(|n| !SETUP_COMMANDS.contains(&n.as_str())).or(names.first().map(|(_, n)| n)).cloned().unwrap_or_default();
    let masked = match names.last() {
        Some((Some("|"), _)) | Some((Some("||"), _)) => true,
        Some((_, n)) => names.len() > 1 && STATUS_ONLY.contains(&n.as_str()),
        None => false,
    };
    Norm { norm: text, head, masked }
}

/// B단계 argv의 모양. `sh -c CODE`는 CODE를 풀어서 본다.
fn normalize_argv(argv: &[String]) -> Norm {
    if let Some(first) = argv.first()
        && INTERPRETERS.contains(&base(first))
        && let Some(pos) = argv.iter().position(|a| a == "-c")
        && let Some(code) = argv.get(pos + 1)
    {
        let inner = normalize(code);
        return Norm { norm: format!("{} -c {{ {} }}", base(first), inner.norm), head: inner.head, masked: inner.masked };
    }
    normalize(&shell_join(argv))
}

fn fingerprint(norm: &str) -> String {
    sha256_hex(norm.as_bytes())[..16].to_string()
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n).collect::<String>() + "…" }
}

/// command 이벤트에 넣을 계측 필드.
fn command_metrics(n: &Norm, session: Option<&str>) -> Map<String, Value> {
    let (turn_seq, turn_id) = current_turn(session);
    obj(json!({
        "cmd_fp": fingerprint(&n.norm), "cmd_norm": clip(&n.norm, NORM_MAX_CHARS), "cmd_head": n.head,
        "exit_masked": n.masked, "turn_seq": turn_seq, "turn_id": turn_id,
    }))
}

/// 출력에서 찾는 오류 문구. 위에서부터 먼저 맞는 분류를 쓴다.
const ERROR_CLASSES: &[(&str, &str)] = &[
    ("resource", r"(?i)no space left on device|disk quota exceeded|cannot allocate memory|out of memory|\bMemoryError\b|\bOOMKilled\b|too many open files|too many connections|resource temporarily unavailable|rate limit|too many requests"),
    ("schema_guess", r"(?i)no such (column|table)|binder error|catalog error|unknown column|(column|relation|table) \S+ does not exist|KeyError|AttributeError|has no attribute"),
    ("cli_usage", r"(?im)unrecognized arguments?|unknown (option|flag|command|subcommand)|invalid option|illegal option|unexpected argument|no such command|error: argument "),
    ("command_missing", r"command not found|ModuleNotFoundError|No module named|cannot find module"),
    ("path_missing", r"No such file or directory|cannot access|Not a directory"),
    ("shell_syntax", r"no matches found|syntax error|parse error|unexpected EOF|unexpected token|bad substitution|unterminated|unmatched"),
    ("permission", r"Permission denied|Operation not permitted|EACCES"),
    ("timeout", r"(?i)timed out|deadline exceeded"),
    ("exception", r"Traceback \(most recent call last\)|panicked at|Exception in thread|UnhandledPromiseRejection|(?m)^fatal: "),
    ("test_fail", r"\bFAILED\b|\b[1-9]\d* failed\b|AssertionError|error\[E\d+\]"),
];

fn error_regexes() -> &'static Vec<(&'static str, Regex)> {
    static RE: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    RE.get_or_init(|| ERROR_CLASSES.iter().map(|(name, pattern)| (*name, Regex::new(pattern).unwrap())).collect())
}

fn mask_line(line: &str) -> String {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let masked = url_password().replace_all(line, "${1}***@");
    re(&TOKEN, r"(ghp_|gho_|ghs_|github_pat_|sk-|xox[abprs]-|AKIA|ASIA|eyJ)[A-Za-z0-9_.\-]+").replace_all(&masked, "***").into_owned()
}

/// 글의 앞뒤만 본다(긴 출력에서 비용을 묶는다). (분류, 맞은 줄)
fn classify_error(text: &str) -> Option<(&'static str, String)> {
    let mut end = text.len().min(SCAN_HEAD_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut start = text.len().saturating_sub(SCAN_TAIL_BYTES).max(end);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    for part in [&text[..end], &text[start..]] {
        for (name, regex) in error_regexes() {
            if let Some(m) = regex.find(part) {
                let from = part[..m.start()].rfind('\n').map_or(0, |i| i + 1);
                let to = part[m.end()..].find('\n').map_or(part.len(), |i| m.end() + i);
                return Some((name, clip(&mask_line(part[from..to].trim()), 200)));
            }
        }
    }
    None
}

/// 읽기 명령의 stdout에서 찾은 줄이 도구·셸의 오류 메시지 모양인가.
fn tool_message(line: &str, head: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    (!head.is_empty() && line.starts_with(&format!("{head}: ")))
        || re(&RE, r"^((zsh|bash|sh|dash|env|xargs)(:| )|\(eval\):\d+|Parse error|Runtime error|[A-Z][a-z]+ Error:|Error:|fatal:|error:)").is_match(line)
}

/// 성공으로 끝난 실행에서 찾은 오류 문구를 에이전트에게 알릴 글. 알릴 일이 아니면 None.
/// 조건은 뷰의 hidden_failure와 같고(종료 코드가 가려졌거나 문구가 stderr에 있음), 셸이 낸 glob 실패는 항상 알린다.
fn post_warning(class: &str, stream: &str, line: &str, masked: bool) -> Option<String> {
    let glob = (line.starts_with("(eval):") || line.starts_with("zsh:")) && line.contains("no matches found");
    if !(masked || stream == "stderr" || glob) {
        return None;
    }
    let mut text = format!("xr: 이 명령은 종료 코드 0으로 끝났지만 출력에 오류 문구가 있다 [{class}]: {line}\n");
    if glob {
        text.push_str("zsh가 glob을 풀지 못해 그 명령은 실행되지 않았다. 패턴을 따옴표로 감싸 다시 실행한다(예: --include='*.ts').\n");
    }
    if masked {
        text.push_str("마지막 단계(| tail, || true, echo 등)가 종료 코드를 가린다. 성공으로 보고하기 전에 실제 결과를 확인한다(예: set -o pipefail. 단계별 코드는 zsh ${pipestatus[1]}, bash ${PIPESTATUS[0]}).\n");
    }
    Some(text)
}

fn turn_file(session: &str) -> PathBuf {
    root().join("run/turn").join(safe_name(session))
}

/// 세션의 현재 작업 단위(사용자 발화 1회). 기록이 없으면 (None, None).
fn current_turn(session: Option<&str>) -> (Option<u64>, Option<String>) {
    let Some(v) = session.filter(|s| !s.is_empty()).and_then(|s| fs::read(turn_file(s)).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return (None, None);
    };
    (v["turn_seq"].as_u64(), v["turn_id"].as_str().map(String::from))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookAgent {
    Claude,
    Agy,
    Codex,
}

impl HookAgent {
    fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Codex => "codex",
        }
    }
}

fn resolve_hook_agent(flag: &str, p: &Value) -> Result<HookAgent> {
    match flag {
        "claude" => Ok(HookAgent::Claude),
        "agy" => Ok(HookAgent::Agy),
        "codex" => Ok(HookAgent::Codex),
        "auto" => {
            if p.get("conversationId").is_some() || p.get("toolCall").is_some() || p.get("hookEventName").is_some() {
                Ok(HookAgent::Agy)
            } else if p.get("turn_id").is_some() && p.get("permission_mode").is_some() {
                Ok(HookAgent::Codex)
            } else {
                Ok(HookAgent::Claude)
            }
        }
        other => bail!("알 수 없는 hook 에이전트: {other} (auto | claude | agy | codex)"),
    }
}

fn agy_session_ids(p: &Value) -> (Option<&str>, Option<&str>) {
    let conv = p["conversationId"].as_str().filter(|s| !s.is_empty());
    let root_conv = p["rootConversationId"].as_str().filter(|s| !s.is_empty());
    match (root_conv, conv) {
        (Some(r), Some(c)) if r != c => (Some(r), Some(c)),
        (Some(r), _) => (Some(r), None),
        (None, c) => (c, None),
    }
}

fn warn_file(conv: &str) -> PathBuf {
    root().join("run/warn").join(safe_name(conv))
}

fn elapsed_ms_since(started: Option<&str>) -> Option<i64> {
    let t = chrono::DateTime::parse_from_rfc3339(started?).ok()?;
    Some((chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_milliseconds().max(0))
}

#[derive(Debug, PartialEq, Eq)]
struct AgyResult<'a> {
    exit_code: Option<i64>,
    body: &'a str,
    is_bg: bool,
    task_id: Option<String>,
    task_log: Option<String>,
}

/// agy의 steps/<idx>/output.txt 경로에서 대응하는 실시간 백그라운드 로그(tasks/task-<idx>.log) 경로를 유도한다.
fn agy_task_log_from_output(output_path: &str) -> Option<PathBuf> {
    let p = Path::new(output_path);
    let idx = p.parent()?.file_name()?.to_str()?;
    let sys_gen = p.parent()?.parent()?.parent()?;
    Some(sys_gen.join("tasks").join(format!("task-{idx}.log")))
}

/// agy PostToolUse의 `result`(또는 steps/<idx>/output.txt)에서 종료 코드·본문·백그라운드 정보를 추출한다.
fn parse_agy_result(text: &str) -> AgyResult<'_> {
    static TASK_ID: OnceLock<Regex> = OnceLock::new();
    static TASK_LOG: OnceLock<Regex> = OnceLock::new();
    let (header, body) = match text.split_once("\n\nCommand output:\n") {
        Some((h, b)) => (h, b),
        None => (text.lines().next().unwrap_or(""), ""),
    };
    let is_bg = header.starts_with("Tool is running as a background task");
    let task_id = is_bg.then(|| re(&TASK_ID, r"task id:\s*(\S+)").captures(text).map(|c| c[1].to_string())).flatten();
    let task_log = is_bg
        .then(|| re(&TASK_LOG, r"Task logs are available at:\s*(?:file://)?(\S+)").captures(text).map(|c| c[1].to_string()))
        .flatten();
    AgyResult { exit_code: exit_code_in(header), body, is_bg, task_id, task_log }
}

/// UserPromptSubmit(Claude/Codex) 또는 PreInvocation(agy): 새 작업 단위를 연다. 발화 내용은 저장하지 않고 길이만 남긴다.
fn hook_prompt(p: &Value, agent: HookAgent) -> Result<()> {
    match agent {
        HookAgent::Agy => {
            let (session, _) = agy_session_ids(p);
            let conv = p["conversationId"].as_str().filter(|s| !s.is_empty());
            let inv = p["invocationNum"].as_u64().unwrap_or(0);
            if inv == 0
                && let Some(session) = session
            {
                ensure_dirs()?;
                let seq = current_turn(Some(session)).0.unwrap_or(0) + 1;
                let (turn_id, started) = (new_id(), now_ts());
                fs::write(turn_file(session), serde_json::to_vec(&json!({"turn_seq": seq, "turn_id": turn_id, "started_at": started}))?)?;
                append(obj(json!({
                    "type": "turn", "ts": started, "phase": "start", "agent": "agy",
                    "session_id": session, "turn_seq": seq, "turn_id": turn_id,
                    "cwd": p["cwd"], "prompt_chars": p["lastUserInput"].as_str().map(|s| s.chars().count()),
                })))?;
            }
            if let Some(c) = conv {
                let wf = warn_file(c);
                if let Ok(text) = fs::read_to_string(&wf) {
                    let _ = fs::remove_file(&wf);
                    if !text.trim().is_empty() {
                        println!("{}", json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]}));
                        return Ok(());
                    }
                }
            }
            println!("{{}}");
            Ok(())
        }
        HookAgent::Claude | HookAgent::Codex => {
            let Some(session) = p["session_id"].as_str().filter(|s| !s.is_empty()) else { return Ok(()) };
            ensure_dirs()?;
            let seq = current_turn(Some(session)).0.unwrap_or(0) + 1;
            let turn_id = p["turn_id"].as_str().filter(|s| !s.is_empty()).map(String::from).unwrap_or_else(new_id);
            let started = now_ts();
            fs::write(turn_file(session), serde_json::to_vec(&json!({"turn_seq": seq, "turn_id": turn_id, "started_at": started}))?)?;
            append(obj(json!({
                "type": "turn", "ts": started, "phase": "start", "agent": agent.as_str(),
                "session_id": session, "turn_seq": seq, "turn_id": turn_id,
                "cwd": p["cwd"], "prompt_chars": p["prompt"].as_str().map(|s| s.chars().count()),
            })))
        }
    }
}

/// Stop: 작업 단위를 닫는다. 같은 발화에서 Stop이 여러 번 오면 마지막 것이 끝 시각이다.
fn hook_stop(p: &Value, agent: HookAgent) -> Result<()> {
    let session = match agent {
        HookAgent::Agy => agy_session_ids(p).0,
        HookAgent::Claude | HookAgent::Codex => p["session_id"].as_str(),
    };
    if agent == HookAgent::Agy
        && let Ok(r) = ensure_dirs()
    {
        let _ = reap_canceled_agy_a(&r);
    }
    if let (Some(seq), Some(turn_id)) = current_turn(session) {
        append(obj(json!({
            "type": "turn", "phase": "end", "agent": agent.as_str(),
            "session_id": session, "turn_seq": seq, "turn_id": turn_id, "cwd": p["cwd"],
        })))?;
    }
    if agent == HookAgent::Agy {
        println!("{}", json!({"decision": "stop"}));
    }
    Ok(())
}

// ---------- 명령 ----------

fn read_stdin_json() -> Result<Value> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(serde_json::from_str(&buf)?)
}

fn hook(phase: &str, agent_flag: &str) -> Result<()> {
    let payload = read_stdin_json()?;
    let agent = resolve_hook_agent(agent_flag, &payload)?;
    match phase {
        "pre" => hook_pre(&payload, agent),
        "post" => hook_post(&payload, agent),
        "session-start" => hook_session_start(&payload, agent),
        "prompt" => hook_prompt(&payload, agent),
        "stop" => hook_stop(&payload, agent),
        _ => bail!("알 수 없는 hook 단계: {phase}"),
    }
}

fn hook_pre(p: &Value, agent: HookAgent) -> Result<()> {
    let (command, tool_use_id, session, agent_id, description, run_in_background, output_path, transcript_path) = match agent {
        HookAgent::Agy => {
            if p["toolCall"]["name"] != "run_command" {
                println!("{{}}");
                return Ok(());
            }
            let args = &p["toolCall"]["args"];
            let cmd = args["CommandLine"].as_str().unwrap_or_default();
            let tu = p["toolCall"]["id"].as_str().unwrap_or_default();
            let (sid, aid) = agy_session_ids(p);
            let out_path = match (p["artifactDirectoryPath"].as_str(), p["stepIdx"].as_u64()) {
                (Some(dir), Some(idx)) => Some(PathBuf::from(dir).join(".system_generated/steps").join(idx.to_string()).join("output.txt")),
                _ => None,
            };
            let tpath = p["transcriptPath"].as_str().filter(|s| !s.is_empty()).map(String::from);
            (
                cmd,
                tu,
                sid,
                aid,
                args["toolSummary"].clone(),
                args["IsDaemon"].as_bool().unwrap_or(false),
                out_path.map(|x| x.to_string_lossy().into_owned()),
                tpath,
            )
        }
        HookAgent::Claude | HookAgent::Codex => {
            if p["tool_name"] != "Bash" {
                return Ok(());
            }
            let cmd = p["tool_input"]["command"].as_str().unwrap_or_default();
            let tu = p["tool_use_id"].as_str().unwrap_or_default();
            let sid = p["session_id"].as_str().filter(|s| !s.is_empty());
            let aid = p["agent_id"].as_str().filter(|s| !s.is_empty());
            let tpath = p["transcript_path"].as_str().filter(|s| !s.is_empty()).map(String::from);
            (
                cmd,
                tu,
                sid,
                aid,
                p["tool_input"]["description"].clone(),
                p["tool_input"]["run_in_background"].as_bool().unwrap_or(false),
                None,
                tpath,
            )
        }
    };
    let cwd = p["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let exec_id = new_id();
    let r = ensure_dirs()?;
    let started = now_ts();
    let agent_pid = match agent {
        HookAgent::Claude => std::env::var("CLAUDE_PID").ok().and_then(|v| v.parse::<i32>().ok()),
        HookAgent::Agy | HookAgent::Codex => None,
    };
    let norm = normalize(command);
    if !tool_use_id.is_empty() {
        let entry = json!({
            "exec_id": exec_id, "tier": "A", "agent": agent.as_str(),
            "tool_use_id": tool_use_id, "session_id": session,
            "started_at": started, "cwd": cwd, "command": command,
            "agent_pid": agent_pid, "claude_pid": agent_pid, "agent_id": agent_id,
            "output_path": output_path, "transcript_path": transcript_path,
            "cmd_head": norm.head, "exit_masked": norm.masked,
        });
        fs::write(r.join("run/a").join(safe_name(tool_use_id)), serde_json::to_vec(&entry)?)?;
    }
    let env_sha = record_environ()?;
    let mut event = obj(json!({
        "type": "command", "ts": started, "exec_id": exec_id, "tier": "A",
        "tool_use_id": tool_use_id, "session_id": session, "agent": agent.as_str(), "agent_id": agent_id,
        "host": hostname(), "user": username(), "uid": unsafe { libc::getuid() },
        "cwd": cwd, "command": command, "argv": Value::Null,
        "environ_sha256": env_sha, "environ_source": "hook",
        "pid": Value::Null, "pgid": Value::Null,
        "run_in_background": run_in_background,
        "description": description,
        "output_path": output_path, "transcript_path": transcript_path,
    }));
    event.extend(command_metrics(&norm, session));
    append(event)?;
    append(obj(json!({"type": "status", "ts": started, "exec_id": exec_id, "state": "running"})))?;
    let mut found = Vec::new();
    detect(command, &cwd, &mut found);
    record_scripts(&exec_id, found)?;
    if agent == HookAgent::Agy {
        println!("{{}}");
    }
    Ok(())
}

fn exit_code_in(text: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)(?:exit (?:code|status)|exited with code)[: ]+(\d+)").unwrap());
    re.captures(text)?.get(1)?.as_str().parse().ok()
}

fn hook_post(p: &Value, agent: HookAgent) -> Result<()> {
    match agent {
        HookAgent::Agy => hook_post_agy(p),
        HookAgent::Claude | HookAgent::Codex => hook_post_claude_codex(p, agent),
    }
}

fn hook_post_agy(p: &Value) -> Result<()> {
    if p["toolCall"]["name"] != "run_command" {
        println!("{{}}");
        return Ok(());
    }
    let tool_use_id = p["toolCall"]["id"].as_str().unwrap_or_default();
    if tool_use_id.is_empty() {
        println!("{{}}");
        return Ok(());
    }
    let entry_path = ensure_dirs()?.join("run/a").join(safe_name(tool_use_id));
    let Ok(raw) = fs::read(&entry_path) else {
        println!("{{}}");
        return Ok(());
    };
    let entry: Value = serde_json::from_slice(&raw).unwrap_or_default();
    let exec_id = entry["exec_id"].as_str().unwrap_or_default().to_string();
    let duration_ms = elapsed_ms_since(entry["started_at"].as_str());
    let err_str = p["error"].as_str().unwrap_or_default();
    let result_text = p["result"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| entry["output_path"].as_str().and_then(|path| fs::read_to_string(path).ok()))
        .unwrap_or_default();
    let parsed = parse_agy_result(&result_text);
    let (state, code, detail) = if !err_str.is_empty() {
        ("failed", exit_code_in(err_str).or(parsed.exit_code), Some(err_str.chars().take(300).collect()))
    } else if parsed.is_bg {
        let d = parsed.task_id.as_deref().map_or_else(|| "background task".to_string(), |id| format!("background task {id}"));
        ("backgrounded", None, Some(d))
    } else if let Some(c) = parsed.exit_code
        && c != 0
    {
        ("failed", Some(c), Some(format!("exited with code {c}")))
    } else {
        ("succeeded", parsed.exit_code.or(Some(0)), None)
    };
    let head = entry["cmd_head"].as_str().unwrap_or_default();
    let reader = READERS.contains(&head);
    let found = if state == "failed" {
        let src = if !err_str.is_empty() { err_str } else { parsed.body };
        classify_error(src).map(|f| ("error", f))
    } else {
        classify_error(parsed.body).filter(|(_, line)| !reader || tool_message(line, head)).map(|f| ("stdout", f))
    };
    append(obj(json!({
        "type": "status", "exec_id": exec_id, "state": state, "exit_code": code, "detail": detail,
        "duration_ms": duration_ms, "background_task_id": parsed.task_id,
        "stdout_bytes": parsed.body.len(),
        "stderr_bytes": Value::Null,
        "error_class": found.as_ref().map(|(_, (class, _))| *class),
        "error_stream": found.as_ref().map(|(stream, _)| *stream),
        "error_line": found.as_ref().map(|(_, (_, line))| line.as_str()),
    })))?;
    if parsed.is_bg
        && let Some(log_path) = parsed.task_log
    {
        append(obj(json!({"type": "log", "exec_id": exec_id, "path": log_path, "stream": "task"})))?;
    }
    let _ = fs::remove_file(entry_path);
    if state == "succeeded" {
        let masked = entry["exit_masked"].as_bool().unwrap_or(false);
        if let Some(text) = found.as_ref().and_then(|(stream, (class, line))| post_warning(class, stream, line, masked))
            && let Some(conv) = p["conversationId"].as_str().filter(|s| !s.is_empty())
        {
            let _ = fs::write(warn_file(conv), text);
        }
    }
    println!("{{}}");
    Ok(())
}

fn hook_post_claude_codex(p: &Value, agent: HookAgent) -> Result<()> {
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
    } else if matches!(agent, HookAgent::Codex) {
        ("exited", None, Some("Codex hook does not provide an exit code".to_string()), None)
    } else {
        ("succeeded", Some(0), None, None)
    };
    // 출력 계측: Claude는 객체({stdout, stderr}), Codex exec_command는 문자열로 올 수 있다.
    let (stdout, stderr, stdout_bytes, stderr_bytes) = if let Some(s) = resp.as_str() {
        (s, "", Some(s.len()), None)
    } else {
        (
            resp["stdout"].as_str().unwrap_or_default(),
            resp["stderr"].as_str().unwrap_or_default(),
            resp["stdout"].as_str().map(str::len),
            resp["stderr"].as_str().map(str::len),
        )
    };
    let head = entry["cmd_head"].as_str().unwrap_or_default();
    let reader = READERS.contains(&head);
    let found = if failure {
        classify_error(p["error"].as_str().unwrap_or_default()).map(|f| ("error", f))
    } else {
        classify_error(stderr).map(|f| ("stderr", f)).or_else(|| classify_error(stdout).filter(|(_, line)| !reader || tool_message(line, head)).map(|f| ("stdout", f)))
    };
    let duration_ms = p.get("duration_ms").filter(|v| !v.is_null()).cloned().or_else(|| elapsed_ms_since(entry["started_at"].as_str()).map(|ms| json!(ms)));
    append(obj(json!({
        "type": "status", "exec_id": exec_id, "state": state, "exit_code": code, "detail": detail,
        "duration_ms": duration_ms, "background_task_id": bg,
        "stdout_bytes": if failure { p["error"].as_str().map(str::len) } else { stdout_bytes },
        "stderr_bytes": stderr_bytes,
        "error_class": found.as_ref().map(|(_, (class, _))| *class),
        "error_stream": found.as_ref().map(|(stream, _)| *stream),
        "error_line": found.as_ref().map(|(_, (_, line))| line.as_str()),
    })))?;
    let _ = fs::remove_file(entry_path);
    if state == "succeeded" || state == "exited" {
        let masked = entry["exit_masked"].as_bool().unwrap_or(false);
        if let Some(text) = found.as_ref().and_then(|(stream, (class, line))| post_warning(class, stream, line, masked)) {
            println!("{}", json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}}));
        }
    }
    Ok(())
}

fn hook_session_start(p: &Value, agent: HookAgent) -> Result<()> {
    let cwd = p["cwd"].as_str().map(PathBuf::from);
    let rows: Vec<Value> = running_b()?
        .into_iter()
        .filter(|e| e["alive"].as_bool().unwrap_or(false))
        .filter(|e| match &cwd {
            Some(c) => e["cwd"].as_str().is_some_and(|x| Path::new(x).starts_with(c)),
            None => true,
        })
        .collect();
    let watch = read_watch_state(&ensure_dirs()?);
    let now = epoch();
    // 검사기가 한 번이라도 돈 적이 있는데 heartbeat가 오래됐으면 멈춘 것이다
    let watch_down = watch["heartbeat_at"].as_f64().map(|t| now - t).filter(|age| *age > WATCH_STALE_SECS);
    if rows.is_empty() && watch_down.is_none() {
        if agent == HookAgent::Agy {
            println!("{{}}");
        }
        return Ok(());
    }
    let mut text = String::new();
    if !rows.is_empty() {
        text.push_str("이 디렉터리에서 xr이 기록한, 아직 실행 중인 작업 (로그: `xj tail <exec_id>`, 목록: `xj ps`):\n");
    }
    for e in rows.iter().take(20) {
        let id = e["exec_id"].as_str().unwrap_or("?");
        let idle = watch["execs"][id]["last_new_at"].as_f64().map(|t| now - t).filter(|d| *d >= WATCH_STALE_SECS);
        text.push_str(&format!(
            "- {} 시작 {} pid {} 로그 {}\n  {}\n{}",
            id,
            e["started_at"].as_str().unwrap_or("?"),
            e["pid"],
            e["log"].as_str().unwrap_or("-"),
            truncate(e["command"].as_str().unwrap_or(""), 200),
            idle.map_or(String::new(), |d| format!("  새 줄 모양이 {}분째 없다(xr watch). 진행 중이라고 단정하지 말고 로그와 프로세스를 확인한다\n", (d / 60.0) as i64))
        ));
    }
    if let Some(age) = watch_down {
        text.push_str(&format!(
            "xr watch 검사기가 {}분째 돌지 않았다. 실행 중인 작업의 정체를 알리지 못한다(확인: `launchctl print gui/$(id -u)/io.xr.watch`, 한 번 실행: `xr watch --once`).\n",
            (age / 60.0) as i64
        ));
    }
    let out = match agent {
        HookAgent::Agy => json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]}),
        HookAgent::Claude | HookAgent::Codex => json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}}),
    };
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

fn begin(pid: Option<i32>, log: Option<PathBuf>, detail: Option<String>, progress: Option<String>, argv: Vec<String>) -> Result<()> {
    let pid = pid.unwrap_or_else(|| unsafe { libc::getppid() });
    let (exec_id, log) = begin_inner(pid, log, detail, progress, &argv)?;
    println!("{exec_id}\t{}", log.display());
    Ok(())
}

/// B단계 시작 기록. 감독 프로세스 pid를 registry에 남긴다. (exec_id, 로그 경로)
fn begin_inner(pid: i32, log: Option<PathBuf>, detail: Option<String>, progress: Option<String>, argv: &[String]) -> Result<(String, PathBuf)> {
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
    let session = current_session_id();
    let entry = json!({
        "exec_id": exec_id, "tier": "B", "pid": pid, "pid_start": pid_start(pid), "cwd": cwd,
        "command": command, "log": log, "started_at": started, "session_id": session, "progress": progress,
    });
    fs::write(r.join("run/b").join(format!("{exec_id}.json")), serde_json::to_vec(&entry)?)?;
    let env_sha = record_environ()?;
    let mut event = obj(json!({
        "type": "command", "ts": started, "exec_id": exec_id, "tier": "B",
        "tool_use_id": Value::Null, "session_id": session, "agent": agent_name(),
        "host": hostname(), "user": username(), "uid": unsafe { libc::getuid() },
        "cwd": cwd, "command": command, "argv": argv,
        "environ_sha256": env_sha, "environ_source": "process",
        "pid": pid, "pgid": pgid, "run_in_background": false, "description": detail, "progress": progress,
    }));
    event.extend(command_metrics(&normalize_argv(argv), session.as_deref()));
    append(event)?;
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
    let (exec_id, log) = begin_inner(me, log, detail, None, &argv)?;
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

// ---------- xr hooks: 에이전트별 설정 등록 ----------

const CLAUDE_HOOKS: &[(&str, Option<&str>, &str)] = &[
    ("PreToolUse", Some("Bash"), "hook pre"),
    ("PostToolUse", Some("Bash"), "hook post"),
    ("PostToolUseFailure", Some("Bash"), "hook post"),
    ("SessionStart", None, "hook session-start"),
    ("UserPromptSubmit", None, "hook prompt"),
    ("Stop", None, "hook stop"),
];

const CODEX_HOOKS: &[(&str, Option<&str>, &str)] = &[
    ("PreToolUse", Some("Bash"), "hook pre --agent codex"),
    ("PostToolUse", Some("Bash"), "hook post --agent codex"),
    ("SessionStart", None, "hook session-start --agent codex"),
    ("UserPromptSubmit", None, "hook prompt --agent codex"),
    ("Stop", None, "hook stop --agent codex"),
];

const AGY_HOOKS: &[(&str, Option<&str>, &str)] = &[
    ("PreToolUse", Some("run_command"), "hook pre --agent agy"),
    ("PostToolUse", Some("run_command"), "hook post --agent agy"),
    ("SessionStart", None, "hook session-start --agent agy"),
    ("PreInvocation", None, "hook prompt --agent agy"),
    ("Stop", None, "hook stop --agent agy"),
];

fn is_xr_cmd(cmd: &str, phase: &str) -> bool {
    let mut parts = cmd.split_whitespace();
    parts.next().is_some_and(|b| base(b) == "xr") && parts.collect::<Vec<_>>().join(" ") == phase
}

fn is_xr_hook(entry: &Value, phase: &str) -> bool {
    if entry["command"].as_str().is_some_and(|c| is_xr_cmd(c, phase)) {
        return true;
    }
    entry["hooks"].as_array().is_some_and(|hs| {
        hs.iter().any(|h| h["command"].as_str().is_some_and(|c| is_xr_cmd(c, phase)))
    })
}

fn write_json_atomic(path: &Path, doc: &Value) -> Result<()> {
    if path.exists() {
        let backup = path.with_extension(format!("json.bak-xr-{}", chrono::Local::now().format("%Y%m%d%H%M%S")));
        fs::copy(path, &backup)?;
        println!("백업: {}", backup.display());
    } else if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.xr-tmp");
    let mut bytes = serde_json::to_vec_pretty(doc)?;
    bytes.push(b'\n');
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn read_json_or_empty(path: &Path) -> Result<Value> {
    match fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("JSON 파싱 실패: {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

fn hooks(action: &str, target: &str, settings: Option<PathBuf>, bin: Option<PathBuf>) -> Result<i32> {
    if target == "all" {
        if settings.is_some() {
            bail!("--target all은 --settings와 함께 쓸 수 없다");
        }
        let mut rc = 0;
        for t in ["claude", "agy", "codex"] {
            println!("=== {t} ===");
            rc |= hooks_one(action, t, None, bin.clone())?;
        }
        return Ok(rc);
    }
    hooks_one(action, target, settings, bin)
}

fn hooks_one(action: &str, target: &str, settings: Option<PathBuf>, bin: Option<PathBuf>) -> Result<i32> {
    let bin = match bin {
        Some(b) => b,
        None => std::env::current_exe()?,
    };
    match target {
        "claude" => {
            let path = settings.unwrap_or_else(|| home().join(".claude/settings.json"));
            hooks_grouped(action, &path, &bin, CLAUDE_HOOKS, None)
        }
        "codex" => {
            let path = settings.unwrap_or_else(|| {
                std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".codex")).join("hooks.json")
            });
            hooks_grouped(
                action,
                &path,
                &bin,
                CODEX_HOOKS,
                Some("참고: Codex TUI에서 /hooks 를 열어 등록된 훅을 신뢰 승인해야 실행됩니다."),
            )
        }
        "agy" => {
            let path = settings.unwrap_or_else(|| home().join(".gemini/config/hooks.json"));
            hooks_agy(action, &path, &bin)
        }
        other => bail!("target은 claude | agy | codex | all 가운데 하나다: {other}"),
    }
}

fn hooks_grouped(action: &str, path: &Path, bin: &Path, spec: &[(&str, Option<&str>, &str)], post_install_note: Option<&str>) -> Result<i32> {
    let mut doc = read_json_or_empty(path)?;
    let present = |doc: &Value, ev: &str, phase: &str| {
        doc["hooks"][ev].as_array().is_some_and(|a| a.iter().any(|e| is_xr_hook(e, phase)))
    };
    match action {
        "status" => {
            let mut missing = 0;
            for (ev, _, phase) in spec {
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
    for (ev, matcher, phase) in spec {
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
            list.into_iter().filter_map(|mut e| {
                if !is_xr_hook(&e, phase) { return Some(e); }
                if let Some(handlers) = e.get_mut("hooks").and_then(Value::as_array_mut) {
                    handlers.retain(|h| !h["command"].as_str().is_some_and(|c| is_xr_cmd(c, phase)));
                    if handlers.is_empty() { return None; }
                    Some(e)
                } else if is_xr_hook(&e, phase) { None } else { Some(e) }
            }).collect()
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
    write_json_atomic(path, &doc)?;
    if action == "install"
        && let Some(note) = post_install_note
    {
        println!("{note}");
    }
    Ok(0)
}

fn hooks_agy(action: &str, path: &Path, bin: &Path) -> Result<i32> {
    let mut doc = read_json_or_empty(path)?;
    let present = |doc: &Value, ev: &str, phase: &str| {
        doc["xr"][ev].as_array().is_some_and(|a| a.iter().any(|e| is_xr_hook(e, phase)))
    };
    match action {
        "status" => {
            let mut missing = 0;
            for (ev, _, phase) in AGY_HOOKS {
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
    if action == "install" {
        let mut xr_block = doc.get("xr").and_then(Value::as_object).cloned().unwrap_or_default();
        for (ev, matcher, phase) in AGY_HOOKS {
            let list = xr_block.get(*ev).and_then(Value::as_array).cloned().unwrap_or_default();
            if list.iter().any(|e| is_xr_hook(e, phase)) {
                continue;
            }
            let handler = json!({"type": "command", "command": format!("{} {phase}", bin.display()), "timeout": 5});
            let entry = match matcher {
                Some(m) => json!({"matcher": m, "hooks": [handler]}),
                None => handler,
            };
            let new_list: Vec<Value> = list.into_iter().chain([entry]).collect();
            xr_block.insert((*ev).to_string(), Value::Array(new_list));
            changed += 1;
            println!("install {ev} → {} {phase}", bin.display());
        }
        if changed > 0 {
            doc["xr"] = Value::Object(xr_block);
        }
    } else if doc.as_object_mut().is_some_and(|m| m.remove("xr").is_some()) {
        changed = AGY_HOOKS.len();
        println!("uninstall xr block from {}", path.display());
    }
    if changed == 0 {
        println!("변경 없음: {}", path.display());
        return Ok(0);
    }
    write_json_atomic(path, &doc)?;
    Ok(0)
}

fn end(exec_id: &str, state: &str, exit_code: Option<i64>, detail: Option<String>) -> Result<()> {
    if !["succeeded", "failed", "killed", "stalled"].contains(&state) {
        bail!("state는 succeeded | failed | killed | stalled 가운데 하나다");
    }
    let entry_path = ensure_dirs()?.join("run/b").join(format!("{}.json", safe_name(exec_id)));
    // B단계 실패 분류: 로그 끝부분의 오류 문구 (A단계는 hook_post가 도구 출력으로 분류한다)
    let found = if state == "failed" {
        fs::read(&entry_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|e| e["log"].as_str().map(PathBuf::from))
            .and_then(|p| read_tail(&p, SCAN_TAIL_BYTES))
            .and_then(|t| classify_error(&t))
    } else {
        None
    };
    append(obj(json!({
        "type": "status", "exec_id": exec_id, "state": state, "exit_code": exit_code, "detail": detail,
        "error_class": found.as_ref().map(|(class, _)| *class),
        "error_stream": found.as_ref().map(|_| "log"),
        "error_line": found.as_ref().map(|(_, line)| line.as_str()),
    })))?;
    let _ = fs::remove_file(entry_path);
    Ok(())
}

/// 파일의 끝 n바이트(깨진 글자는 바꿔 읽는다).
fn read_tail(path: &Path, n: usize) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(n as u64))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn epoch() -> f64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ---------- 같은 실패 차단 ----------

/// 종료 상태 이벤트의 실패 서명. None이면 세지 않는다(성공, 신호, lost 등).
fn failure_signature(s: &Value) -> Option<String> {
    let code = s["exit_code"].as_i64();
    let detail = s["detail"].as_str().unwrap_or_default();
    match s["state"].as_str()? {
        "stalled" => Some(format!("stalled:{}", detail.strip_prefix("stalled ").unwrap_or(detail))),
        // run-long이 옛 xr에 남긴 정체 기록
        "killed" if code == Some(75) && detail.starts_with("stalled") => Some(format!("stalled:{}", detail.strip_prefix("stalled ").unwrap_or(detail))),
        "killed" if code == Some(124) => Some("timeout".into()),
        "failed" if detail.starts_with("positive control") => Some("positive_control".into()),
        "failed" => Some(s["error_class"].as_str().map(String::from).unwrap_or_else(|| format!("exit:{}", code.map_or("?".into(), |c| c.to_string())))),
        _ => None,
    }
}

fn breaker(as_json: bool, reset: Option<String>, window_hours: i64, cwd: Option<PathBuf>, argv: Vec<String>) -> Result<i32> {
    let norm = normalize_argv(&argv);
    let fp = fingerprint(&norm.norm);
    let cwd = cwd.map_or_else(std::env::current_dir, Ok)?;
    let cwd = fs::canonicalize(&cwd).unwrap_or(cwd).to_string_lossy().into_owned();
    if let Some(reason) = reset {
        if reason.trim().is_empty() {
            bail!("--reset 이유가 비었다");
        }
        append(obj(json!({"type": "retry_reset", "cmd_fp": fp, "cmd_norm": clip(&norm.norm, NORM_MAX_CHARS), "cwd": cwd, "reason": reason,
            "session_id": std::env::var("CLAUDE_CODE_SESSION_ID").ok()})))?;
        println!("같은 실패 횟수를 0으로 돌렸다: {} ({cwd})", norm.norm);
        return Ok(0);
    }
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(window_hours)).to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let recent = |e: &Value| e["ts"].as_str().is_some_and(|t| t >= cutoff.as_str());
    let same_dir = |e: &Value| e["cwd"].as_str().is_some_and(|c| fs::canonicalize(c).map_or(c == cwd, |p| p.to_string_lossy() == cwd));
    let ids: HashSet<String> = spool_events("command")?
        .into_iter()
        .filter(|c| c["tier"] == "B" && c["cmd_fp"] == fp.as_str() && recent(c) && same_dir(c))
        .filter_map(|c| c["exec_id"].as_str().map(String::from))
        .collect();
    let logs: HashMap<String, String> = spool_events("log")?
        .into_iter()
        .filter_map(|l| Some((l["exec_id"].as_str()?.to_string(), l["path"].as_str()?.to_string())))
        .filter(|(id, _)| ids.contains(id))
        .collect();
    // (시각, 실패면 Some(항목) / 성공·reset이면 None)
    let mut timeline: Vec<(String, Option<Value>)> = Vec::new();
    for s in spool_events("status")? {
        let Some(id) = s["exec_id"].as_str().filter(|id| ids.contains(*id)) else { continue };
        let ts = s["ts"].as_str().unwrap_or_default().to_string();
        if s["state"] == "succeeded" {
            timeline.push((ts, None));
        } else if let Some(sig) = failure_signature(&s) {
            timeline.push((ts.clone(), Some(json!({"exec_id": id, "ended_at": ts, "signature": sig, "exit_code": s["exit_code"], "log": logs.get(id)}))));
        }
    }
    for r in spool_events("retry_reset")? {
        if r["cmd_fp"] == fp.as_str() && r["cwd"] == cwd.as_str() && recent(&r) {
            timeline.push((r["ts"].as_str().unwrap_or_default().to_string(), None));
        }
    }
    timeline.sort_by(|a, b| a.0.cmp(&b.0));
    let mut failures: Vec<Value> = Vec::new();
    for (_, item) in timeline {
        match item {
            Some(f) => failures.push(f),
            None => failures.clear(),
        }
    }
    let last_sig = failures.last().map(|f| f["signature"].clone());
    let same = failures.iter().rev().take_while(|f| Some(&f["signature"]) == last_sig.as_ref()).count();
    let reason = if same >= BREAKER_SAME {
        Some(format!("same_signature_attempts>={BREAKER_SAME}"))
    } else if failures.len() >= BREAKER_TOTAL {
        Some(format!("total_failures>={BREAKER_TOTAL}"))
    } else {
        None
    };
    let shown: Vec<&Value> = failures.iter().rev().take(BREAKER_TOTAL).rev().collect();
    if as_json {
        println!("{}", json!({"ok": true, "schema_version": SCHEMA, "allowed": reason.is_none(), "reason": reason,
            "cmd_norm": norm.norm, "cmd_fp": fp, "cwd": cwd, "same_signature": same, "failures": failures.len(),
            "window_hours": window_hours, "recent": shown}));
        return Ok(0);
    }
    println!("{}  ({cwd}, 최근 {window_hours}시간)", norm.norm);
    println!("같은 실패 연속 {same}회(상한 {BREAKER_SAME}), 성공 없이 실패 {}회(상한 {BREAKER_TOTAL})", failures.len());
    for f in shown {
        println!("  {} {} {} exit={} {}", f["exec_id"].as_str().unwrap_or("?"), f["ended_at"].as_str().unwrap_or("?"),
            f["signature"].as_str().unwrap_or("?"), f["exit_code"], f["log"].as_str().unwrap_or("-"));
    }
    match reason {
        Some(r) => {
            println!("막힘: {r}. 원인을 확인한 뒤 사람이 풀어 준다: xr breaker --reset '<이유>' -- <명령>");
            Ok(BREAKER_EXIT)
        }
        None => Ok(0),
    }
}

// ---------- 줄 모양과 주기 검사 ----------

/// 시각·숫자·ID를 가린 줄 모양. run-long의 shape()와 같은 규칙이다.
fn line_shape(line: &str) -> String {
    static HEXISH: OnceLock<Regex> = OnceLock::new();
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    let a = re(&HEXISH, r"\b[0-9a-fA-F]{7,}\b").replace_all(line, |c: &regex::Captures| {
        if c[0].chars().any(|x| x.is_ascii_digit()) { "#".to_string() } else { c[0].to_string() }
    });
    let b = re(&NUMBER, r"\d+(?:[.:/-]\d+)*").replace_all(&a, "#");
    b.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect()
}

fn read_watch_state(r: &Path) -> Value {
    fs::read(r.join("run/watch.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}))
}

fn notify(title: &str, body: &str) {
    let clean = |s: &str| s.replace(['"', '\\'], "'").replace('\n', " ");
    let script = format!("display notification \"{}\" with title \"{}\"", clean(body), clean(title));
    let _ = Command::new("/usr/bin/osascript").args(["-e", &script]).output();
}

fn watch(threshold: f64, with_notify: bool, as_json: bool) -> Result<()> {
    if !(threshold > 0.0 && threshold.is_finite()) {
        bail!("--threshold는 0보다 큰 초 단위 값이다");
    }
    let r = ensure_dirs()?;
    let now = epoch();
    let mut state = read_watch_state(&r);
    let mut execs = state["execs"].as_object().cloned().unwrap_or_default();
    // 검사기가 한동안 돌지 않았으면(잠자기 등) 그 시간은 정체로 세지 않는다
    if let Some(gap) = state["heartbeat_at"].as_f64().map(|t| now - t).filter(|g| *g > 180.0) {
        for e in execs.values_mut() {
            for key in ["last_new_at", "last_output_at"] {
                if let Some(t) = e[key].as_f64() {
                    e[key] = json!(t + gap);
                }
            }
        }
    }
    let rows: Vec<Value> = running_b()?.into_iter().filter(|e| e["alive"].as_bool().unwrap_or(false)).collect();
    let live: HashSet<String> = rows.iter().filter_map(|e| e["exec_id"].as_str().map(String::from)).collect();
    let mut suspects = Vec::new();
    let mut watched = 0;
    for e in &rows {
        let (Some(id), Some(log)) = (e["exec_id"].as_str(), e["log"].as_str()) else { continue };
        // 진전 선언이 있으면 감독자(run-long)가 본다
        if e["progress"].as_str().is_some_and(|p| !p.trim().is_empty() && !p.starts_with("none")) {
            execs.remove(id);
            continue;
        }
        watched += 1;
        let mut entry = execs.remove(id).unwrap_or_else(|| json!({"shapes": [], "last_new_at": now, "last_output_at": now, "bytes": 0, "alerted": []}));
        let bytes = fs::metadata(log).map(|m| m.len()).unwrap_or(0);
        if entry["bytes"].as_u64() != Some(bytes) {
            entry["bytes"] = json!(bytes);
            entry["last_output_at"] = json!(now);
            let mut seen: HashSet<String> = entry["shapes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
            let before = seen.len();
            for line in read_tail(Path::new(log), WATCH_TAIL_BYTES).unwrap_or_default().lines() {
                let shape = line_shape(line);
                if !shape.is_empty() && seen.len() < WATCH_MAX_SHAPES {
                    seen.insert(sha256_hex(shape.as_bytes())[..12].to_string());
                }
            }
            if seen.len() > before {
                entry["last_new_at"] = json!(now);
            }
            let mut list: Vec<String> = seen.into_iter().collect();
            list.sort();
            entry["shapes"] = json!(list);
        }
        let idle = now - entry["last_new_at"].as_f64().unwrap_or(now);
        if idle >= threshold {
            let kind = if now - entry["last_output_at"].as_f64().unwrap_or(now) >= threshold { "quiet" } else { "flat" };
            let command = truncate(e["command"].as_str().unwrap_or(""), 120);
            let first = !entry["alerted"].as_array().is_some_and(|a| a.iter().any(|k| k == kind));
            if first {
                append(obj(json!({"type": "stall_suspected", "exec_id": id, "kind": kind, "idle_secs": idle as i64,
                    "threshold_secs": threshold, "log": log, "command": command})))?;
                if with_notify {
                    let what = if kind == "quiet" { "출력이 없다" } else { "같은 모양의 줄만 나온다" };
                    notify("xr: 진전 없는 실행", &format!("{}분째 {what}: {command} (xj tail {id})", (idle / 60.0) as i64));
                }
                if let Some(a) = entry["alerted"].as_array_mut() {
                    a.push(json!(kind));
                }
            }
            suspects.push(json!({"exec_id": id, "kind": kind, "idle_secs": idle as i64, "command": command, "log": log, "notified_now": first}));
        }
        execs.insert(id.to_string(), entry);
    }
    // 끝난 실행의 기록을 닫는다
    let gone: Vec<String> = execs.keys().filter(|id| !live.contains(*id)).cloned().collect();
    for id in gone {
        if execs.remove(&id).is_some_and(|e| e["alerted"].as_array().is_some_and(|a| !a.is_empty())) {
            append(obj(json!({"type": "stall_cleared", "exec_id": id, "detail": "exec ended"})))?;
        }
    }
    state = json!({"heartbeat_at": now, "heartbeat": now_ts(), "threshold_secs": threshold, "execs": execs});
    let path = r.join("run/watch.json");
    let tmp = r.join(format!("run/watch.json.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(&state)?)?;
    fs::rename(&tmp, &path)?;
    if as_json {
        println!("{}", json!({"ok": true, "schema_version": SCHEMA, "data": {"running": rows.len(), "watched": watched, "suspects": suspects}}));
    } else {
        println!("실행 중 {}개, 감시 {}개, 진전 없음 {}개", rows.len(), watched, suspects.len());
        for s in &suspects {
            println!("  {} {} {}분째  {}", s["exec_id"].as_str().unwrap_or("?"), s["kind"].as_str().unwrap_or("?"),
                s["idle_secs"].as_i64().unwrap_or(0) / 60, s["command"].as_str().unwrap_or(""));
        }
    }
    Ok(())
}

/// 로그에서 같은 줄 모양이 가장 길게 이어진 구간: (줄 수, 구간 시작 줄 번호, 처음 줄, 마지막 줄, 전체 줄 수, 모양 종류 수)
fn longest_same_shape(text: &str) -> (usize, usize, String, String, usize, usize) {
    let (mut best, mut best_at, mut best_first, mut best_last) = (0usize, 0usize, String::new(), String::new());
    let (mut run, mut run_at, mut run_first, mut prev) = (0usize, 0usize, String::new(), String::new());
    let mut shapes: HashSet<String> = HashSet::new();
    let mut total = 0;
    for (number, line) in text.lines().enumerate() {
        let shape = line_shape(line);
        if shape.is_empty() {
            continue;
        }
        total += 1;
        if shape == prev {
            run += 1;
        } else {
            (run, run_at, run_first) = (1, number + 1, line.to_string());
            prev = shape.clone();
        }
        if run > best {
            (best, best_at, best_first, best_last) = (run, run_at, run_first.clone(), line.to_string());
        }
        shapes.insert(shape);
    }
    (best, best_at, best_first, best_last, total, shapes.len())
}

/// 줄 앞의 HH:MM:SS 두 개 사이의 초. 자정을 넘으면 하루를 더한다.
fn clock_span(first: &str, last: &str) -> Option<i64> {
    static CLOCK: OnceLock<Regex> = OnceLock::new();
    let secs = |line: &str| -> Option<i64> {
        let c = re(&CLOCK, r"(?:^|[ T\[])(\d{2}):(\d{2}):(\d{2})\b").captures(line)?;
        Some(c[1].parse::<i64>().ok()? * 3600 + c[2].parse::<i64>().ok()? * 60 + c[3].parse::<i64>().ok()?)
    };
    let (a, b) = (secs(first)?, secs(last)?);
    Some(if b >= a { b - a } else { b + 86400 - a })
}

fn stalls(days: i64, as_json: bool) -> Result<()> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let mut commands: HashMap<String, Value> = HashMap::new();
    for c in spool_events("command")? {
        if c["tier"] == "B" && c["ts"].as_str().is_some_and(|t| t >= cutoff.as_str()) && let Some(id) = c["exec_id"].as_str() {
            commands.insert(id.to_string(), c);
        }
    }
    let mut ended: HashMap<String, Value> = HashMap::new();
    for s in spool_events("status")? {
        if s["state"] != "running" && s["state"] != "deleted" && let Some(id) = s["exec_id"].as_str().filter(|id| commands.contains_key(*id)) {
            ended.insert(id.to_string(), s);
        }
    }
    let mut rows = Vec::new();
    for l in spool_events("log")? {
        let (Some(id), Some(path)) = (l["exec_id"].as_str(), l["path"].as_str()) else { continue };
        let Some(c) = commands.get(id) else { continue };
        let Ok(bytes) = fs::read(path) else { continue };
        let (run, at, first, last, total, kinds) = longest_same_shape(&String::from_utf8_lossy(&bytes));
        let end = ended.get(id);
        let duration = end.and_then(|e| Some((chrono::DateTime::parse_from_rfc3339(e["ts"].as_str()?).ok()? - chrono::DateTime::parse_from_rfc3339(c["ts"].as_str()?).ok()?).num_seconds()));
        rows.push(json!({"exec_id": id, "started_at": c["ts"], "state": end.map(|e| e["state"].clone()), "exit_code": end.map(|e| e["exit_code"].clone()),
            "duration_secs": duration, "lines": total, "shapes": kinds, "same_shape_run": run, "run_start_line": at,
            "run_span_secs": clock_span(&first, &last), "sample": truncate(&last, 100), "command": truncate(c["command"].as_str().unwrap_or(""), 100), "log": path}));
    }
    rows.sort_by_key(|r| std::cmp::Reverse((r["run_span_secs"].as_i64().unwrap_or(-1), r["same_shape_run"].as_u64().unwrap_or(0))));
    if as_json {
        println!("{}", json!({"ok": true, "schema_version": SCHEMA, "data": rows}));
        return Ok(());
    }
    println!("{:<26} {:<9} {:>7} {:>6} {:>6} {:>8}  COMMAND / 반복된 줄", "EXEC_ID", "STATE", "DUR", "LINES", "RUN", "RUN_SPAN");
    let secs = |v: &Value| v.as_i64().map_or("-".to_string(), |s| format!("{}m{:02}s", s / 60, s % 60));
    for r in rows.iter().filter(|r| r["same_shape_run"].as_u64().unwrap_or(0) >= 3) {
        println!("{:<26} {:<9} {:>7} {:>6} {:>6} {:>8}  {}\n{:<26} {}", r["exec_id"].as_str().unwrap_or("?"), r["state"].as_str().unwrap_or("-"),
            secs(&r["duration_secs"]), r["lines"], r["same_shape_run"], secs(&r["run_span_secs"]), r["command"].as_str().unwrap_or(""),
            "", r["sample"].as_str().unwrap_or(""));
    }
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

fn ps(as_json: bool, cwd: Option<PathBuf>, here: Option<PathBuf>, all: bool, stale: bool) -> Result<()> {
    let r = ensure_dirs()?;
    let _ = reap_canceled_agy_a(&r);
    let mut rows = running_b()?;
    if all {
        for (_, mut e) in read_entries(&r.join("run/a")) {
            let pid = e["agent_pid"].as_i64().or_else(|| e["claude_pid"].as_i64()).unwrap_or(0) as i32;
            let alive = pid == 0 || pid_alive(pid);
            e["alive"] = json!(alive);
            if alive || stale {
                rows.push(e);
            }
        }
    }
    if let Some(c) = cwd {
        let c = fs::canonicalize(&c).unwrap_or(c);
        rows.retain(|e| e["cwd"].as_str().is_some_and(|x| Path::new(x).starts_with(&c)));
    }
    if let Some(h) = here {
        let mut scope = Scope::new(h, None);
        rows.retain(|e| scope.dir_matches(e["cwd"].as_str()));
    }
    if as_json {
        println!("{}", json!({"ok": true, "schema_version": SCHEMA, "data": rows}));
        return Ok(());
    }
    if rows.is_empty() {
        println!("실행 중인 작업 없음");
        return Ok(());
    }
    println!("{:<26} {:<4} {:<8} {:<6} {:>8}  {:<40} COMMAND", "EXEC_ID", "TIER", "AGENT", "ALIVE", "ELAPSED", "CWD");
    for e in &rows {
        let cwd = e["cwd"].as_str().unwrap_or("").replace(&home().to_string_lossy().into_owned(), "~");
        println!(
            "{:<26} {:<4} {:<8} {:<6} {:>8}  {:<40} {}",
            e["exec_id"].as_str().unwrap_or("?"),
            e["tier"].as_str().unwrap_or("?"),
            e["agent_id"].as_str().map_or("-".to_string(), |a| a.chars().take(8).collect()),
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
    let session = current_session_id();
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

/// 디렉터리가 속한 git 저장소의 공용 .git 경로. worktree끼리는 같은 값이다.
fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    let out = Command::new("git").arg("-C").arg(dir).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    Some(fs::canonicalize(&p).unwrap_or(p))
}

/// "여기"의 판정. 디렉터리 기준: 그 아래이거나 같은 git 저장소(worktree 포함).
struct Scope {
    dir: PathBuf,
    repo: Option<PathBuf>,
    session: Option<String>,
    cache: HashMap<String, Option<PathBuf>>,
}

impl Scope {
    fn new(dir: PathBuf, session: Option<String>) -> Self {
        let dir = fs::canonicalize(&dir).unwrap_or(dir);
        let repo = git_common_dir(&dir);
        Scope { dir, repo, session, cache: HashMap::new() }
    }

    fn dir_matches(&mut self, cwd: Option<&str>) -> bool {
        let Some(c) = cwd else { return false };
        let canonical = fs::canonicalize(c).unwrap_or_else(|_| PathBuf::from(c));
        if canonical.starts_with(&self.dir) {
            return true;
        }
        if self.repo.is_none() {
            return false;
        }
        let theirs = self.cache.entry(c.to_string()).or_insert_with(|| git_common_dir(Path::new(c)));
        theirs.is_some() && *theirs == self.repo
    }

    fn session_matches(&self, sid: Option<&str>) -> bool {
        self.session.is_some() && sid == self.session.as_deref()
    }
}

/// 로그가 있는 실행 하나(후보)
struct Cand {
    exec_id: String,
    tier: String,
    agent: String,
    log: String,
    started: String,
    cwd: Option<String>,
    session: Option<String>,
    command: String,
    state: String,
    running: bool,
}

impl Cand {
    fn line(&self) -> String {
        let started = chrono::DateTime::parse_from_rfc3339(&self.started)
            .map(|t| t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
            .unwrap_or_else(|_| "?".into());
        let cwd = self.cwd.as_deref().unwrap_or("").replace(&home().to_string_lossy().into_owned(), "~");
        let state = if self.running { format!("running {}", elapsed(&self.started)) } else { self.state.clone() };
        format!("{}\t{}\t{}\t{}\t{}", self.exec_id, state, started, cwd, truncate(&self.command, 100).replace('\t', " "))
    }
}

/// 로그 기록이 있는 실행 전부, 늦게 시작한 것이 앞. include_a=true면 output_path가 있는 A단계 실행도 포함한다.
fn log_candidates(include_a: bool) -> Result<Vec<Cand>> {
    let mut cmds: HashMap<String, Value> = HashMap::new();
    for c in spool_events("command")? {
        if let Some(id) = c["exec_id"].as_str() {
            cmds.insert(id.to_string(), c);
        }
    }
    let mut states: HashMap<String, String> = HashMap::new();
    for s in spool_events("status")? {
        if let (Some(id), Some(st)) = (s["exec_id"].as_str(), s["state"].as_str()) {
            states.insert(id.to_string(), st.to_string());
        }
    }
    let running: HashSet<String> = running_b()?
        .iter()
        .filter(|e| e["alive"].as_bool().unwrap_or(false))
        .filter_map(|e| e["exec_id"].as_str().map(String::from))
        .collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for l in spool_events("log")? {
        let Some(id) = l["exec_id"].as_str() else { continue };
        if !seen.insert(id.to_string()) {
            continue;
        }
        let c = cmds.get(id);
        let text = |k: &str| c.and_then(|c| c[k].as_str()).map(String::from);
        out.push(Cand {
            exec_id: id.to_string(),
            tier: text("tier").unwrap_or_else(|| "B".into()),
            agent: text("agent").unwrap_or_else(|| "unknown".into()),
            log: l["path"].as_str().unwrap_or_default().to_string(),
            started: l["ts"].as_str().unwrap_or_default().to_string(),
            cwd: text("cwd"),
            session: text("session_id"),
            command: text("command").unwrap_or_default(),
            state: states.get(id).cloned().unwrap_or_else(|| "?".into()),
            running: running.contains(id),
        });
    }
    let running_a: HashSet<String> = read_entries(&ensure_dirs()?.join("run/a"))
        .into_iter()
        .filter_map(|(_, e)| e["exec_id"].as_str().map(String::from))
        .collect();
    for (id, c) in &cmds {
        if seen.contains(id) {
            continue;
        }
        let Some(out_path) = c["output_path"].as_str().filter(|s| !s.is_empty()) else { continue };
        let live_task_log = agy_task_log_from_output(out_path).filter(|p| p.is_file());
        let is_running = running_a.contains(id);
        // 기본 보기(include_a=false)에서도 agy의 실시간 백그라운드 로그(tasks/task-<idx>.log)가 있으면 포함한다.
        if !include_a && live_task_log.is_none() {
            continue;
        }
        let log_path = match (&live_task_log, is_running || !Path::new(out_path).is_file()) {
            (Some(tl), true) => tl.to_string_lossy().into_owned(),
            _ => out_path.to_string(),
        };
        let text = |k: &str| c[k].as_str().map(String::from);
        out.push(Cand {
            exec_id: id.clone(),
            tier: text("tier").unwrap_or_else(|| "A".into()),
            agent: text("agent").unwrap_or_else(|| "unknown".into()),
            log: log_path,
            started: text("ts").unwrap_or_default(),
            cwd: text("cwd"),
            session: text("session_id"),
            command: text("command").unwrap_or_default(),
            state: states.get(id).cloned().unwrap_or_else(|| "?".into()),
            running: is_running,
        });
    }
    out.sort_by(|a, b| b.started.cmp(&a.started));
    Ok(out)
}

/// 종료 코드: 0 = 하나를 골랐다, 3 = 여럿이라 고르지 못했다(후보를 stdout에 출력).
fn select(target: &str, cwd: Option<PathBuf>, list: bool, recent: usize) -> Result<i32> {
    ensure_dirs()?;
    let all = log_candidates(false)?;
    let pick = |c: &Cand| {
        println!("{}\t{}", c.exec_id, c.log);
        Ok(0)
    };
    if !list && target != "here" && target != "latest" {
        // exec_id 또는 앞부분. 로그 기록이 없으면(A단계 등) 그대로 돌려준다
        return match all.iter().find(|c| c.exec_id.starts_with(target)) {
            Some(c) => pick(c),
            None => {
                println!("{target}\t");
                Ok(0)
            }
        };
    }
    let session = current_session_id();
    let mut scope = Scope::new(cwd.map_or_else(std::env::current_dir, Ok)?, session);
    // 호출한 세션의 실행이 있으면 그것만, 없으면 디렉터리·저장소 기준
    let own: Vec<&Cand> = all.iter().filter(|c| scope.session_matches(c.session.as_deref())).collect();
    let near: Vec<&Cand> = all.iter().filter(|c| scope.dir_matches(c.cwd.as_deref())).collect();
    let narrow = |f: &dyn Fn(&Cand) -> bool| -> Vec<&Cand> {
        let mine: Vec<&Cand> = own.iter().copied().filter(|c| f(c)).collect();
        if mine.is_empty() { near.iter().copied().filter(|c| f(c)).collect() } else { mine }
    };
    let running = narrow(&|c| c.running);
    if list {
        let mut ended = narrow(&|c| !c.running);
        ended.truncate(recent);
        for c in running.iter().chain(ended.iter()) {
            println!("{}", c.line());
        }
        return Ok(0);
    }
    if target == "here" {
        match running.len() {
            1 => {
                eprintln!("here = {} (실행 중)", running[0].exec_id);
                return pick(running[0]);
            }
            0 => {}
            n => {
                eprintln!("여기서 실행 중인 작업이 {n}개다");
                for c in &running {
                    println!("{}", c.line());
                }
                return Ok(3);
            }
        }
    }
    let Some(c) = narrow(&|_| true).first().copied() else {
        bail!("{}와 같은 저장소에서 기록된 로그가 없다 (전체 목록: xj recent 20 B)", scope.dir.display());
    };
    let note = if target == "here" { "여기서 실행 중인 작업이 없어 가장 최근 것" } else { "가장 최근 것" };
    eprintln!("{target} = {} ({note}, {})", c.exec_id, if c.running { "running" } else { c.state.as_str() });
    pick(c)
}

const DASHBOARD: &str = include_str!("../share/dashboard.html");
const LOG_TAIL_BYTES: u64 = 256 * 1024;
const LOG_CHUNK_BYTES: u64 = 1024 * 1024;
const GREP_MAX_LINES: usize = 2000;

impl Cand {
    fn to_json(&self, here: bool) -> Value {
        json!({
            "exec_id": self.exec_id, "tier": self.tier, "agent": self.agent,
            "running": self.running, "state": self.state, "started_at": self.started,
            "cwd": self.cwd, "session_id": self.session, "command": self.command, "log": self.log, "here": here,
        })
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 3 <= b.len() && s.is_char_boundary(i + 1) && s.is_char_boundary(i + 3) => match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                Ok(v) => {
                    out.push(v);
                    i += 2;
                }
                Err(_) => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 로그의 일부. from이 없으면 끝부분, 있으면 그 위치부터(따라 읽기). grep이 있으면 전체에서 맞는 줄만.
fn api_log(c: &Cand, q: &HashMap<String, String>) -> Result<Value> {
    let mut f = File::open(&c.log).with_context(|| format!("로그 파일을 열 수 없다: {}", c.log))?;
    let size = f.metadata()?.len();
    if let Some(pat) = q.get("grep").filter(|p| !p.is_empty()) {
        let re = Regex::new(pat).map_err(|e| anyhow::anyhow!("정규식 오류: {e}"))?;
        let mut raw = Vec::new();
        f.read_to_end(&mut raw)?;
        let text = String::from_utf8_lossy(&raw);
        let hits: Vec<String> = text.lines().enumerate().filter(|(_, l)| re.is_match(l)).map(|(i, l)| format!("{}:{l}", i + 1)).collect();
        let shown = hits.len().min(GREP_MAX_LINES);
        return Ok(json!({"size": size, "matches": hits.len(), "truncated": hits.len() > shown, "text": hits[hits.len() - shown..].join("\n")}));
    }
    let from = match q.get("from").and_then(|v| v.parse::<u64>().ok()) {
        Some(n) if n <= size => n,
        Some(_) => 0, // 파일이 줄었다: 처음부터
        None => size.saturating_sub(LOG_TAIL_BYTES),
    };
    f.seek(SeekFrom::Start(from))?;
    let mut raw = Vec::new();
    f.take(LOG_CHUNK_BYTES).read_to_end(&mut raw)?;
    // 여러 바이트 문자 중간에서 끊지 않는다: 끝의 미완성 바이트는 다음 요청으로 넘긴다
    let mut end = raw.len();
    while end > 0 && end > raw.len().saturating_sub(4) && std::str::from_utf8(&raw[..end]).is_err_and(|e| e.error_len().is_none()) {
        end -= 1;
    }
    Ok(json!({"size": size, "from": from, "next": from + end as u64, "text": String::from_utf8_lossy(&raw[..end])}))
}

fn api_exec(r: &Path, c: &Cand, here: bool) -> Result<Value> {
    let mut v = c.to_json(here);
    let mine = |kind: &str| -> Result<Vec<Value>> { Ok(spool_events(kind)?.into_iter().filter(|e| e["exec_id"].as_str() == Some(c.exec_id.as_str())).collect()) };
    if let Some(cmd) = mine("command")?.pop() {
        for k in ["argv", "description", "pid", "host", "agent", "agent_id"] {
            v[k] = cmd[k].clone();
        }
    }
    v["statuses"] = json!(mine("status")?);
    let scripts: Vec<Value> = mine("exec_script")?
        .into_iter()
        .map(|mut e| {
            let sha = e["sha256"].as_str().unwrap_or_default().to_string();
            e["size"] = json!(fs::metadata(r.join("scripts").join(&sha)).map(|m| m.len()).ok());
            e
        })
        .collect();
    v["scripts"] = json!(scripts);
    v["log_size"] = json!(fs::metadata(&c.log).map(|m| m.len()).ok());
    Ok(v)
}

/// (상태 코드, content-type, 본문)
fn route(r: &Path, base: &Path, default_tier: &str, path: &str, q: &HashMap<String, String>) -> Result<(u16, &'static str, Vec<u8>)> {
    const JSON: &str = "application/json; charset=utf-8";
    let ok = |v: Value| Ok((200, JSON, v.to_string().into_bytes()));
    let mut scope = Scope::new(base.to_path_buf(), None);
    match path {
        "/" => Ok((200, "text/html; charset=utf-8", DASHBOARD.as_bytes().to_vec())),
        "/api/list" => {
            let all = q.get("scope").is_some_and(|s| s == "all");
            let tier = q.get("tier").map(String::as_str).filter(|s| !s.is_empty()).unwrap_or(default_tier);
            let include_a = tier == "all";
            let agent_filter = q.get("agent").map(String::as_str).filter(|s| !s.is_empty() && *s != "all");
            let recent = q.get("recent").and_then(|v| v.parse::<usize>().ok()).unwrap_or(30);
            let mut ended = 0;
            let mut items = Vec::new();
            for c in log_candidates(include_a)? {
                let here = scope.dir_matches(c.cwd.as_deref());
                if !all && !here {
                    continue;
                }
                if let Some(af) = agent_filter
                    && c.agent != af
                {
                    continue;
                }
                if !c.running {
                    ended += 1;
                    if ended > recent {
                        continue;
                    }
                }
                items.push(c.to_json(here));
            }
            items.sort_by_key(|i| !i["running"].as_bool().unwrap_or(false));
            ok(json!({"dir": scope.dir, "repo": scope.repo, "default_tier": default_tier, "tier": tier, "items": items}))
        }
        "/api/exec" | "/api/log" => {
            let id = q.get("id").map(String::as_str).unwrap_or("");
            let Some(c) = log_candidates(true)?.into_iter().find(|c| c.exec_id == id) else {
                return Ok((404, JSON, json!({"error": "그 exec_id의 로그 기록이 없다"}).to_string().into_bytes()));
            };
            if path == "/api/log" {
                return match api_log(&c, q) {
                    Ok(v) => ok(v),
                    Err(e) => Ok((400, JSON, json!({"error": format!("{e:#}")}).to_string().into_bytes())),
                };
            }
            let here = scope.dir_matches(c.cwd.as_deref());
            ok(api_exec(r, &c, here)?)
        }
        "/api/script" => {
            let sha = q.get("sha").map(String::as_str).unwrap_or("");
            if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok((400, JSON, json!({"error": "sha256이 아니다"}).to_string().into_bytes()));
            }
            match fs::read(r.join("scripts").join(sha)) {
                Ok(body) => Ok((200, "text/plain; charset=utf-8", body)),
                Err(_) => Ok((404, JSON, json!({"error": "저장된 스크립트가 없다"}).to_string().into_bytes())),
            }
        }
        _ => Ok((404, JSON, json!({"error": "없는 경로"}).to_string().into_bytes())),
    }
}

fn handle(mut stream: TcpStream, r: &Path, base: &Path, port: u16, default_tier: &str) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let host = lines.clone().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.trim().to_string()));
    // 다른 사이트가 이름만 바꿔 이 서버를 읽지 못하게 Host를 확인한다(DNS rebinding)
    let allowed = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let (code, ctype, body) = if method != "GET" {
        (405, "text/plain; charset=utf-8", b"GET only".to_vec())
    } else if !host.is_some_and(|h| allowed.contains(&h)) {
        (403, "text/plain; charset=utf-8", b"bad host".to_vec())
    } else {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let q: HashMap<String, String> =
            query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (percent_decode(k), percent_decode(v))).collect();
        route(r, base, default_tier, path, &q).unwrap_or_else(|e| (500, "text/plain; charset=utf-8", format!("{e:#}").into_bytes()))
    };
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    Ok(())
}

fn serve(port: u16, cwd: Option<PathBuf>, tier: &str) -> Result<()> {
    let default_tier = match tier {
        "b" | "B" => "b".to_string(),
        "all" | "ALL" | "a" | "A" => "all".to_string(),
        other => bail!("tier는 b | all 가운데 하나다: {other}"),
    };
    let r = ensure_dirs()?;
    let base = cwd.map_or_else(std::env::current_dir, Ok)?;
    let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| format!("127.0.0.1:{port}에 열 수 없다 (다른 포트: xj serve <포트>)"))?;
    let port = listener.local_addr()?.port();
    println!("http://127.0.0.1:{port}/");
    eprintln!("여기 = {} · 기본 보기 = {default_tier} · 읽기 전용, 이 컴퓨터에서만 접속된다 · 끝내려면 Ctrl+C", base.display());
    for stream in listener.incoming().flatten() {
        let (r, base, dt) = (r.clone(), base.clone(), default_tier.clone());
        std::thread::spawn(move || {
            let _ = handle(stream, &r, &base, port, &dt);
        });
    }
    Ok(())
}

/// agy에서 manage_task(kill) 등으로 취소된 백그라운드 실행은 PostToolUse가 오지 않아 run/a에 남는다.
/// output_path(steps/<idx>/output.txt)의 첫 줄이 취소 문구면 killed로 마감하고 run/a 표식을 지운다.
fn agy_output_canceled(entry: &Value) -> bool {
    if entry["agent"].as_str() != Some("agy") {
        return false;
    }
    let Some(path) = entry["output_path"].as_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    text.lines().next().map(str::trim).is_some_and(|line| line.starts_with("Command was terminated by signal or canceled"))
}

fn reap_canceled_agy_a(r: &Path) -> Result<Vec<String>> {
    let mut canceled = Vec::new();
    for (path, e) in read_entries(&r.join("run/a")) {
        if agy_output_canceled(&e) {
            let id = e["exec_id"].as_str().unwrap_or_default().to_string();
            let duration_ms = elapsed_ms_since(e["started_at"].as_str());
            append(obj(json!({
                "type": "status", "exec_id": id, "state": "killed",
                "detail": "canceled in agy (no post hook)",
                "duration_ms": duration_ms,
            })))?;
            let _ = fs::remove_file(path);
            canceled.push(id);
        }
    }
    Ok(canceled)
}

fn gc(keep_days: u64, as_json: bool) -> Result<()> {
    let r = ensure_dirs()?;
    let mut report = Map::new();
    let canceled = reap_canceled_agy_a(&r)?;
    report.insert("canceled".into(), json!(canceled));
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
    // 2. A단계: 에이전트 프로세스가 사라졌거나 24시간이 지나도 종료 이벤트가 없으면 lost
    for (path, e) in read_entries(&r.join("run/a")) {
        let pid = e["agent_pid"].as_i64().or_else(|| e["claude_pid"].as_i64()).unwrap_or(0) as i32;
        let age = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
        let gone = (pid > 0 && !pid_alive(pid)) || age > Duration::from_secs(A_STALE_SECS);
        if gone {
            let id = e["exec_id"].as_str().unwrap_or_default().to_string();
            append(obj(json!({"type": "status", "exec_id": id, "state": "lost",
                "detail": if pid > 0 && !pid_alive(pid) { format!("agent pid {pid} gone without post hook") } else { "no post hook within 24h".to_string() }})))?;
            let _ = fs::remove_file(path);
            lost.push(id);
        }
    }
    report.insert("lost".into(), json!(lost));
    // 오래된 세션의 작업 단위 표식 삭제
    if let Ok(rd) = fs::read_dir(r.join("run/turn")) {
        for entry in rd.flatten() {
            let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d > Duration::from_secs(TURN_STALE_SECS));
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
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
        Cmd::Hook { phase, agent } => hook(&phase, &agent),
        Cmd::Begin { pid, log, detail, progress, argv } => begin(pid, log, detail, progress, argv),
        Cmd::End { exec_id, state, exit_code, detail } => end(&exec_id, &state, exit_code, detail),
        Cmd::Record => record(),
        Cmd::Ps { json, cwd, here, all, stale } => ps(json, cwd, here, all, stale),
        Cmd::Select { target, cwd, list, recent } => select(&target, cwd, list, recent).map(|c| std::process::exit(c)),
        Cmd::Count => count(),
        Cmd::LogPath { target, all } => log_path(&target, all),
        Cmd::Serve { port, cwd, tier } => serve(port, cwd, &tier),
        Cmd::Gc { keep_days, json } => gc(keep_days, json),
        Cmd::Run { limit, grace, log, detail, argv } => run(limit, grace, log, detail, argv).map(|c| std::process::exit(c)),
        Cmd::Hooks { action, target, settings, bin } => hooks(&action, &target, settings, bin).map(|c| std::process::exit(c)),
        Cmd::Breaker { json, reset, window_hours, cwd, argv } => breaker(json, reset, window_hours, cwd, argv).map(|c| std::process::exit(c)),
        Cmd::Watch { once: _, threshold, no_notify, json } => watch(threshold, !no_notify, json),
        Cmd::Stalls { days, json } => stalls(days, json),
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
        assert_eq!(mask_value("ANTIGRAVITY_CONVERSATION_ID", "c-1"), "c-1");
        assert_eq!(mask_value("ANTIGRAVITY_ROOT_CONVERSATION_ID", "r-1"), "r-1");
        assert_eq!(mask_value("CODEX_SESSION_ID", "x-1"), "x-1");
        assert_eq!(mask_value("CODEX_THREAD_ID", "t-1"), "t-1");
        assert_eq!(mask_value("ANTIGRAVITY_CSRF_TOKEN", "secret"), "***");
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
        assert_eq!(exit_code_in("exit status 1"), Some(1));
        assert_eq!(exit_code_in("Command exited with code 3."), Some(3));
        assert_eq!(exit_code_in("nothing"), None);
    }

    #[test]
    fn parses_agy_result_header_and_body() {
        let ok = "Command exited with code 0.\n\nCommand output:\nhello\nexit code 99\n";
        assert_eq!(parse_agy_result(ok), AgyResult { exit_code: Some(0), body: "hello\nexit code 99\n", is_bg: false, task_id: None, task_log: None });
        let fail = "Command exited with code 3.\n\nCommand output:\nboom\r\n";
        assert_eq!(parse_agy_result(fail), AgyResult { exit_code: Some(3), body: "boom\r\n", is_bg: false, task_id: None, task_log: None });
        let bg = "Tool is running as a background task with task id: abc/task-1\nTask logs are available at: file:///tmp/task-1.log\n";
        assert_eq!(
            parse_agy_result(bg),
            AgyResult { exit_code: None, body: "", is_bg: true, task_id: Some("abc/task-1".into()), task_log: Some("/tmp/task-1.log".into()) }
        );
        // 본문에 백그라운드 안내 문구가 들어 있어도 헤더가 정상 종료면 오탐하지 않는다
        let body_mentions_bg = "Command exited with code 0.\n\nCommand output:\nTool is running as a background task with task id: fake/1\n";
        assert!(!parse_agy_result(body_mentions_bg).is_bg);
        assert_eq!(parse_agy_result(body_mentions_bg).exit_code, Some(0));
    }

    fn norm(cmd: &str) -> String {
        normalize(cmd).norm
    }

    #[test]
    fn normalizes_commands_to_a_shape() {
        assert_eq!(norm("cd /a/b && cargo test --release foo_bar 2>&1 | tail -20"), "cd <path> && cargo test --release foo_bar 2>&1 | tail <n>");
        assert_eq!(norm("cat a.txt b.txt /tmp/c"), "cat <path>+");
        assert_eq!(norm("sqlite3 ~/x.sqlite3 \"select 1\""), "sqlite3 <path> <str>");
        assert_eq!(norm("FOO=1 python3 - <<'EOF'\nprint('a | b; c')\nEOF\necho done"), "FOO=<v> python3 - <<HEREDOC; echo done");
        assert_eq!(norm("git log --oneline -n 5 main feature other"), "git log --oneline -n <n> main <arg>+");
        assert_eq!(norm("for f in a b; do echo $f; done"), "for f in <arg>+; do echo <var>; done");
        assert_eq!(norm("x=$(date +%s | cut -c1-3); echo $x # note; ignored"), "x=<v>; echo <var>");
        // 값만 다른 두 명령은 같은 지문이다
        assert_eq!(fingerprint(&norm("grep -n 'foo' src/a.rs")), fingerprint(&norm("grep -n \"bar baz\" lib/b.rs")));
    }

    #[test]
    fn finds_head_and_masked_exit() {
        let n = normalize("cd ~/x; export A=1; uv run pytest -q tests/");
        assert_eq!((n.head.as_str(), n.masked), ("uv", false));
        assert!(normalize("make build 2>&1 | tail -5").masked);
        assert!(normalize("make build || true").masked);
        assert!(normalize("make build; echo rc=$?").masked);
        assert!(!normalize("set -o pipefail; make build && make test").masked);
        assert!(!normalize("echo hi").masked);
        assert_eq!(normalize_argv(&["bash".into(), "-c".into(), "pytest -q | tail -3".into()]), Norm { norm: "bash -c { pytest -q | tail <n> }".into(), head: "pytest".into(), masked: true });
    }

    #[test]
    fn classifies_error_text() {
        assert_eq!(classify_error("ok\nParse error: no such column: status\n  select"), Some(("schema_guess", "Parse error: no such column: status".into())));
        assert_eq!(classify_error("(eval):1: no matches found: /x/*.db").unwrap().0, "shell_syntax");
        assert_eq!(classify_error("cat: nope: No such file or directory").unwrap().0, "path_missing");
        assert_eq!(classify_error("usage: tool [-h]\ntool: error: unrecognized arguments: --x").unwrap().0, "cli_usage");
        // 도움말 출력(usage 줄만 있고 인자 오류 문구가 없음)은 인자 오류가 아니다
        assert_eq!(classify_error("Usage: xr <COMMAND>\n\nCommands:\n  hook  Claude Code hook"), None);
        assert_eq!(classify_error("usage: record-feedback add [-h] --agent {claude,codex}\n\noptions:\n  -h, --help"), None);
        assert_eq!(classify_error("all good\n3 passed"), None);
        assert_eq!(classify_error("test result: ok. 10 passed; 0 failed; 0 ignored"), None);
        assert_eq!(classify_error("2 passed, 1 failed").unwrap().0, "test_fail");
        assert_eq!(classify_error("fatal: bad token ghp_abcDEF123 at https://u:pw@h/x").unwrap().1, "fatal: bad token *** at https://u:***@h/x");
        assert!(tool_message("ls: /nope: No such file or directory", "ls"));
        assert!(tool_message("(eval):1: no matches found: /x/*.db", "ls"));
        assert!(tool_message("Parse error near line 1: no such column: status", "sqlite3"));
        assert!(!tool_message("KeyError는 키가 없을 때 난다", "cat"));
        assert!(post_warning("test_fail", "stdout", "1 failed", true).unwrap().contains("종료 코드를 가린다"));
        assert_eq!(post_warning("test_fail", "stdout", "1 failed", false), None);
        assert!(post_warning("exception", "stderr", "fatal: x", false).is_some());
        let glob = post_warning("shell_syntax", "stdout", "(eval):1: no matches found: --include=*.ts", false).unwrap();
        assert!(glob.contains("따옴표") && !glob.contains("가린다"));
        assert_eq!(post_warning("shell_syntax", "stdout", "|Young men and women, unmatched among warmongers", false), None);
        let long = "x".repeat(200_000) + "\nzsh: command not found: foo\n";
        assert_eq!(classify_error(&long).unwrap().0, "command_missing");
    }

    #[test]
    fn shapes_lines_and_finds_repeats() {
        assert_eq!(line_shape("10:12:59 진행 중 run 6"), line_shape("09:58:06  진행 중 run 12"));
        assert_ne!(line_shape("진행 중 run 6"), line_shape("일시 정지: run 6"));
        assert_eq!(line_shape("deploy 2a1f18c done"), "deploy # done");
        assert_eq!(line_shape("the facade decided"), "the facade decided");
        let text = "start\n09:58:06 진행 중 run 6\n09:59:13 진행 중 run 6\n10:12:59 진행 중 run 6\n끝\n";
        let (run, at, first, last, total, kinds) = longest_same_shape(text);
        assert_eq!((run, at, total, kinds), (3, 2, 5, 3));
        assert_eq!(clock_span(&first, &last), Some(14 * 60 + 53));
        assert_eq!(clock_span("23:59:50 a", "00:00:10 a"), Some(20));
    }

    #[test]
    fn signs_failures_for_the_breaker() {
        assert_eq!(failure_signature(&json!({"state": "stalled", "exit_code": 75, "detail": "stalled flat"})).unwrap(), "stalled:flat");
        assert_eq!(failure_signature(&json!({"state": "killed", "exit_code": 124, "detail": "time limit"})).unwrap(), "timeout");
        assert_eq!(failure_signature(&json!({"state": "killed", "exit_code": 143, "detail": "signal 15"})), None);
        assert_eq!(failure_signature(&json!({"state": "failed", "exit_code": 1, "error_class": "resource"})).unwrap(), "resource");
        assert_eq!(failure_signature(&json!({"state": "failed", "exit_code": 7})).unwrap(), "exit:7");
        assert_eq!(failure_signature(&json!({"state": "succeeded", "exit_code": 0})), None);
        assert_eq!(classify_error("write failed: No space left on device\nTraceback (most recent call last)").unwrap().0, "resource");
        assert_eq!(norm("scripts/deploy_dev.sh run 2a1f18c"), norm("scripts/deploy_dev.sh run d6a8099"));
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
