//! 启动框里列的历史对话（2026-11-16 用户定：对话可以挑）：
//! - Claude Code：`<配置目录>/projects/<文件夹编码>/<会话 ID>.jsonl`，直接读实际存在的 `.jsonl`
//!   本体文件。标题先用会话标题（`customTitle`），再用摘要（`summary`），再用最后一句提问
//!   （`lastPrompt`），都没有时用第一句提问；空会话或已删文件不列。
//! - Codex：`<CODEX_HOME>/sessions/YYYY/MM/DD/rollout-*.jsonl`（第一行 `session_meta` 带 `id` 和
//!   `cwd`），配合 `session_index.jsonl`（`/rename` 改的标题）和 `state_*.sqlite`（`threads` 表，含
//!   归档标记、标题和 `rollout_path`）；只列本体 `.jsonl` 文件仍存在的非归档、非空会话。
//! - Antigravity CLI：`~/.gemini/antigravity-cli/conversation_summaries.db` 的
//!   `conversation_summaries` 表，按 `workspace_uris` 匹配文件夹、过滤掉子 Agent 对话，并校验
//!   `conversations/<ID>.db`（或 `.pb`）本体文件仍存在（避免清理工具删文件后残留的索引记录继续出现）。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local, NaiveDateTime, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::cli::AgentKind;

/// 最多列几个（按最近用过排）。
const MAX_LISTED: usize = 50;
/// 找标题时读文件尾部多少字节。
const TAIL_BYTES: u64 = 256 * 1024;
/// 找第一句提问时读文件头部多少字节。
const HEAD_BYTES: u64 = 256 * 1024;
/// 标题最多几个字。
const TITLE_CHARS: usize = 80;
/// 读外部 Agent 的 SQLite 索引时最多等锁多久（不卡启动框）。
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(200);

/// 一个能接着的对话。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversation {
    /// 会话 ID，传给对应 Agent 的续聊参数。
    pub id: String,
    pub title: String,
    /// 最后一次写记录的时间。
    pub modified: SystemTime,
}

/// 各家 Agent 放对话记录的目录；生产按环境变量和用户目录找，测试默认全空（不碰真实主目录）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentHistoryDirs {
    /// Claude Code：`CLAUDE_CONFIG_DIR` 或 `~/.claude`。
    pub claude: Option<PathBuf>,
    /// Codex：`CODEX_HOME` 或 `~/.codex`。
    pub codex: Option<PathBuf>,
    /// Antigravity CLI：`~/.gemini/antigravity-cli`。
    pub antigravity: Option<PathBuf>,
}

impl AgentHistoryDirs {
    /// 本机各家 Agent 的默认目录。
    pub fn system() -> Self {
        Self {
            claude: claude_config_dir(),
            codex: codex_config_dir(),
            antigravity: antigravity_config_dir(),
        }
    }

    /// 列出 `kind` 在 `folder` 里的历史对话，最近用过的在前。阻塞：会读文件或 SQLite，放到后台。
    pub fn conversations(&self, kind: AgentKind, folder: &Path) -> Vec<Conversation> {
        match kind {
            AgentKind::ClaudeCode => self
                .claude
                .as_deref()
                .map(|dir| claude_conversations(dir, folder))
                .unwrap_or_default(),
            AgentKind::Codex => self
                .codex
                .as_deref()
                .map(|dir| codex_conversations(dir, folder))
                .unwrap_or_default(),
            AgentKind::Antigravity => self
                .antigravity
                .as_deref()
                .map(|dir| antigravity_conversations(dir, folder))
                .unwrap_or_default(),
            AgentKind::Generic => Vec::new(),
        }
    }
}

/// Claude Code 放配置和对话记录的目录：`CLAUDE_CONFIG_DIR`，没设是 `~/.claude`。
pub fn claude_config_dir() -> Option<PathBuf> {
    env_dir("CLAUDE_CONFIG_DIR").or_else(|| dirs::home_dir().map(|home| home.join(".claude")))
}

/// Codex 放配置和对话记录的目录：`CODEX_HOME`，没设是 `~/.codex`。
pub fn codex_config_dir() -> Option<PathBuf> {
    env_dir("CODEX_HOME").or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
}

/// Antigravity CLI 放配置和对话记录的目录：`~/.gemini/antigravity-cli`。
pub fn antigravity_config_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".gemini").join("antigravity-cli"))
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// Claude Code 在 `folder` 里的对话，最近用过的在前，最多 [`MAX_LISTED`] 个。
/// 没聊过、目录不在时是空的。阻塞：会读文件，放到后台。
pub fn claude_conversations(config: &Path, folder: &Path) -> Vec<Conversation> {
    let project = config.join("projects").join(claude_project_name(folder));
    let Ok(entries) = std::fs::read_dir(project) else {
        return Vec::new();
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|entry| {
            let path = entry.path();
            // 用 std::fs::metadata 校验目标会话文件真实存在（过滤悬空符号链接和空文件）。
            let meta = std::fs::metadata(&path).ok()?;
            (meta.is_file() && meta.len() > 0).then(|| {
                (
                    meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    path,
                )
            })
        })
        .collect();
    files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    files
        .into_iter()
        .filter_map(|(modified, path)| {
            let id = path.file_stem()?.to_string_lossy().into_owned();
            let title = conversation_title(&path)?;
            Some(Conversation {
                id,
                title,
                modified,
            })
        })
        .take(MAX_LISTED)
        .collect()
}

/// Antigravity CLI 在 `folder` 里的对话，最近用过的在前，最多 [`MAX_LISTED`] 个。
/// 先检查 `conversations/` 下真实存在的会话文件（`.db` / `.pb`），再读 `conversation_summaries.db`
/// （只读）按 `workspace_uris` 匹配 `folder`、过滤子 Agent 和已清理掉本体文件的残留索引。
pub fn antigravity_conversations(config: &Path, folder: &Path) -> Vec<Conversation> {
    let existing = antigravity_existing_ids(config);
    if existing.is_empty() {
        return Vec::new();
    }
    let db_path = config.join("conversation_summaries.db");
    let Some(conn) = open_readonly_sqlite(&db_path) else {
        return Vec::new();
    };
    let keys = FolderKeys::new(folder);
    let primary_sql = "SELECT conversation_id, title, preview, last_modified_time, workspace_uris \
                       FROM conversation_summaries \
                       WHERE parent_conversation_id = '' AND nesting_depth = 0";
    let fallback_sql = "SELECT conversation_id, title, preview, last_modified_time, workspace_uris \
                        FROM conversation_summaries";
    let Ok(mut stmt) = conn
        .prepare(primary_sql)
        .or_else(|_| conn.prepare(fallback_sql))
    else {
        return Vec::new();
    };
    let Ok(mut rows) = stmt.query([]) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let Ok(id) = row.get::<_, String>(0) else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() || !existing.contains(id) {
            continue;
        }
        let uris_raw = row.get::<_, String>(4).unwrap_or_default();
        if !workspace_uris_match(&uris_raw, &keys) {
            continue;
        }
        let title = row.get::<_, String>(1).unwrap_or_default();
        let preview = row.get::<_, String>(2).unwrap_or_default();
        let Some(title) = clean(&title).or_else(|| clean(&preview)) else {
            continue;
        };
        let modified = row
            .get_ref(3)
            .ok()
            .and_then(parse_sqlite_time)
            .unwrap_or(UNIX_EPOCH);
        found.push(Conversation {
            id: id.to_string(),
            title,
            modified,
        });
    }
    found.sort_by_key(|item| std::cmp::Reverse(item.modified));
    found.truncate(MAX_LISTED);
    found
}

/// Antigravity CLI 在 `conversations/` 下真实存在的会话 ID（只认 `.db` / `.pb` 本体文件，
/// 不算 `.db-wal` / `.db-shm` 这类伴随文件）。
fn antigravity_existing_ids(config: &Path) -> HashSet<String> {
    let Ok(entries) = std::fs::read_dir(config.join("conversations")) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let ext = path.extension()?.to_str()?;
            if !matches!(ext, "db" | "pb") {
                return None;
            }
            let meta = std::fs::metadata(&path).ok()?;
            if !meta.is_file() || meta.len() == 0 {
                return None;
            }
            Some(path.file_stem()?.to_string_lossy().into_owned())
        })
        .collect()
}

/// Codex 在 `folder` 里的对话，最近用过的在前，最多 [`MAX_LISTED`] 个。
/// 结合 `session_index.jsonl`、`state_*.sqlite` 和 `sessions/**/*.jsonl` 读取，跳过已归档和空会话。
pub fn codex_conversations(config: &Path, folder: &Path) -> Vec<Conversation> {
    let keys = FolderKeys::new(folder);
    let index_titles = codex_session_index_titles(&config.join("session_index.jsonl"));
    let sqlite = codex_sqlite_state(config, &keys, &index_titles);

    let mut by_id: HashMap<String, Conversation> = sqlite.matching;
    let mut files = Vec::new();
    collect_jsonl_files(&config.join("sessions"), &mut files);
    files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));

    let mut matched_files = 0usize;
    for (file_modified, path) in files {
        let Some((id, cwd)) = codex_rollout_meta(&path) else {
            continue;
        };
        if sqlite.archived.contains(&id) {
            continue;
        }
        if !keys.matches(Path::new(&cwd)) {
            continue;
        }
        let title = index_titles
            .get(&id)
            .cloned()
            .or_else(|| sqlite.titles.get(&id).cloned())
            .or_else(|| codex_rollout_first_prompt(&path));
        let Some(title) = title else {
            continue;
        };
        by_id
            .entry(id.clone())
            .and_modify(|existing| {
                if file_modified > existing.modified {
                    existing.modified = file_modified;
                }
                if index_titles.contains_key(&id) {
                    existing.title = title.clone();
                }
            })
            .or_insert(Conversation {
                id,
                title,
                modified: file_modified,
            });
        matched_files += 1;
        if matched_files >= MAX_LISTED {
            break;
        }
    }

    let mut listed: Vec<Conversation> = by_id.into_values().collect();
    listed.sort_by_key(|item| std::cmp::Reverse(item.modified));
    listed.truncate(MAX_LISTED);
    listed
}

/// Claude Code 给文件夹起的记录目录名：字母和数字以外的字符都换成 `-`
/// （`E:\vibe\ssh` → `E--vibe-ssh`）。
fn claude_project_name(folder: &Path) -> String {
    folder
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// 一个对话的标题；读不出来（空会话、读不了）时 `None`。
fn conversation_title(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    // 从文件中间开始读时第一行多半不完整，丢掉。
    let lines: Vec<&str> = tail.lines().skip(usize::from(start > 0)).collect();
    if let Some(title) = title_in_tail(lines.into_iter()) {
        return Some(title);
    }
    let mut file = File::open(path).ok()?;
    let mut head = Vec::new();
    (&mut file).take(HEAD_BYTES).read_to_end(&mut head).ok()?;
    first_prompt(String::from_utf8_lossy(&head).lines())
}

/// 尾部里最后写的会话标题，没有就摘要，再没有就最后一句提问。
fn title_in_tail<'a>(lines: impl DoubleEndedIterator<Item = &'a str>) -> Option<String> {
    let (mut custom, mut summary, mut last_prompt) = (None, None, None);
    for line in lines.rev() {
        if custom.is_some() {
            break;
        }
        let wanted = (custom.is_none() && line.contains("\"customTitle\""))
            || (summary.is_none() && line.contains("\"summary\""))
            || (last_prompt.is_none() && line.contains("\"lastPrompt\""));
        if !wanted {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let text = |key: &str| record.get(key).and_then(Value::as_str).and_then(clean);
        match record.get("type").and_then(Value::as_str) {
            Some("custom-title") if custom.is_none() => custom = text("customTitle"),
            Some("summary") if summary.is_none() => summary = text("summary"),
            Some("last-prompt") if last_prompt.is_none() => last_prompt = text("lastPrompt"),
            _ => {}
        }
    }
    custom.or(summary).or(last_prompt)
}

/// 头部里用户的第一句话（不算系统塞进来的、以 `<` 开头的命令记录）。
fn first_prompt<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    lines
        .filter(|line| line.contains("\"user\""))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record.get("type").and_then(Value::as_str) == Some("user"))
        .filter(|record| record.get("isMeta").and_then(Value::as_bool) != Some(true))
        .find_map(|record| {
            let content = record.get("message")?.get("content")?;
            let text = match content {
                Value::String(text) => Some(text.as_str()),
                Value::Array(blocks) => blocks.iter().find_map(|block| {
                    (block.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| block.get("text").and_then(Value::as_str))
                        .flatten()
                }),
                _ => None,
            }?;
            (!text.trim_start().starts_with('<'))
                .then(|| clean(text))
                .flatten()
        })
}

/// 从 `session_index.jsonl` 读取每个会话 ID 的最新标题（`/rename` 会往后追加）。
fn codex_session_index_titles(path: &Path) -> HashMap<String, String> {
    let Ok(file) = File::open(path) else {
        return HashMap::new();
    };
    let mut titles = HashMap::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = record
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if let Some(title) = record
            .get("thread_name")
            .and_then(Value::as_str)
            .and_then(clean)
        {
            titles.insert(id.to_string(), title);
        }
    }
    titles
}

#[derive(Default)]
struct CodexSqliteState {
    matching: HashMap<String, Conversation>,
    titles: HashMap<String, String>,
    archived: HashSet<String>,
}

/// 找到 `<codex_home>` 下版本号最新的 `state_<N>.sqlite`（或 `state.sqlite`）。
fn newest_codex_state_db(config: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(config).ok()?;
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let rank = if name == "state.sqlite" {
            Some(0)
        } else {
            name.strip_prefix("state_")
                .and_then(|rest| rest.strip_suffix(".sqlite"))
                .and_then(|num| num.parse::<u64>().ok())
                .map(|n| n + 1)
        };
        if let Some(rank) = rank
            && best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank)
        {
            best = Some((rank, path));
        }
    }
    best.map(|(_, path)| path)
}

/// 从 Codex 的 `state_*.sqlite` 的 `threads` 表读会话标题、归档状态以及本目录会话。
/// 只有 `rollout_path` 指向的会话文件真实存在时才直接收入 `matching`；没有 `rollout_path`
/// 列时仅提供标题和归档标记，实际列表以 `sessions/**/*.jsonl` 为准，避免已删除会话残留。
fn codex_sqlite_state(
    config: &Path,
    keys: &FolderKeys,
    index_titles: &HashMap<String, String>,
) -> CodexSqliteState {
    let mut state = CodexSqliteState::default();
    let Some(db_path) = newest_codex_state_db(config) else {
        return state;
    };
    let Some(conn) = open_readonly_sqlite(&db_path) else {
        return state;
    };
    let (mut stmt, has_rollout_path) = match conn
        .prepare("SELECT id, cwd, title, updated_at, archived, rollout_path FROM threads")
    {
        Ok(stmt) => (stmt, true),
        Err(_) => match conn.prepare("SELECT id, cwd, title, updated_at, archived FROM threads") {
            Ok(stmt) => (stmt, false),
            Err(_) => return state,
        },
    };
    let Ok(mut rows) = stmt.query([]) else {
        return state;
    };
    while let Ok(Some(row)) = rows.next() {
        let Ok(id) = row.get::<_, String>(0) else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        let archived = row.get::<_, i64>(4).unwrap_or(0) != 0;
        if archived {
            state.archived.insert(id.to_string());
            continue;
        }
        let sqlite_title = row.get::<_, String>(2).ok().and_then(|t| clean(&t));
        if let Some(title) = &sqlite_title {
            state.titles.insert(id.to_string(), title.clone());
        }
        if !has_rollout_path {
            continue;
        }
        let rollout_path = row.get::<_, String>(5).unwrap_or_default();
        if !codex_rollout_exists(config, &rollout_path) {
            continue;
        }
        let cwd = row.get::<_, String>(1).unwrap_or_default();
        if cwd.is_empty() || !keys.matches(Path::new(&cwd)) {
            continue;
        }
        let Some(title) = index_titles.get(id).cloned().or(sqlite_title) else {
            continue;
        };
        let modified = row
            .get_ref(3)
            .ok()
            .and_then(parse_sqlite_time)
            .unwrap_or(UNIX_EPOCH);
        state.matching.insert(
            id.to_string(),
            Conversation {
                id: id.to_string(),
                title,
                modified,
            },
        );
    }
    state
}

fn codex_rollout_exists(config: &Path, raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = Path::new(trimmed);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        config.join(path)
    };
    std::fs::metadata(&resolved).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

/// 递归收集 `dir` 下所有真实存在的 `.jsonl` 文件和它们的修改时间。
fn collect_jsonl_files(dir: &Path, out: &mut Vec<(SystemTime, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_jsonl_files(&path, out);
        } else if meta.is_file()
            && meta.len() > 0
            && path.extension().is_some_and(|ext| ext == "jsonl")
        {
            out.push((meta.modified().unwrap_or(UNIX_EPOCH), path));
        }
    }
}

/// 读 Codex rollout 文件前几行里的 `session_meta`（`id` 和 `cwd`）。
fn codex_rollout_meta(path: &Path) -> Option<(String, String)> {
    let file = File::open(path).ok()?;
    for line in BufReader::new(file).lines().take(8).map_while(Result::ok) {
        if !line.contains("\"session_meta\"") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if record.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let payload = record.get("payload")?;
        let id = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())?;
        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())?;
        return Some((id.to_string(), cwd.to_string()));
    }
    None
}

/// 读 Codex rollout 文件头部里的第一句用户提问：优先 `event_msg` 的 `user_message`，
/// 其次 `response_item` 里非系统注入的 `user` 消息。
fn codex_rollout_first_prompt(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut head = Vec::new();
    (&mut file).take(HEAD_BYTES).read_to_end(&mut head).ok()?;
    let text = String::from_utf8_lossy(&head);
    let mut fallback = None;
    for line in text.lines() {
        let maybe_event = line.contains("\"user_message\"");
        let maybe_item = fallback.is_none() && line.contains("\"response_item\"");
        if !maybe_event && !maybe_item {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match record.get("type").and_then(Value::as_str) {
            Some("event_msg") => {
                let Some(payload) = record.get("payload") else {
                    continue;
                };
                if payload.get("type").and_then(Value::as_str) != Some("user_message") {
                    continue;
                }
                if let Some(prompt) = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .and_then(clean)
                {
                    return Some(prompt);
                }
            }
            Some("response_item") if fallback.is_none() => {
                let Some(payload) = record.get("payload") else {
                    continue;
                };
                if payload.get("type").and_then(Value::as_str) != Some("message")
                    || payload.get("role").and_then(Value::as_str) != Some("user")
                {
                    continue;
                }
                if let Some(text) = codex_message_text(payload.get("content")) {
                    let trimmed = text.trim_start();
                    if !trimmed.starts_with('<') && !trimmed.starts_with("# AGENTS.md") {
                        fallback = clean(text);
                    }
                }
            }
            _ => {}
        }
    }
    fallback
}

fn codex_message_text(content: Option<&Value>) -> Option<&str> {
    match content? {
        Value::String(text) => Some(text.as_str()),
        Value::Array(blocks) => blocks.iter().find_map(|block| {
            let kind = block.get("type").and_then(Value::as_str)?;
            matches!(kind, "input_text" | "text")
                .then(|| block.get("text").and_then(Value::as_str))
                .flatten()
        }),
        _ => None,
    }
}

fn open_readonly_sqlite(path: &Path) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(SQLITE_BUSY_TIMEOUT);
    Some(conn)
}

fn parse_sqlite_time(value: ValueRef<'_>) -> Option<SystemTime> {
    match value {
        ValueRef::Integer(n) => unix_time(n),
        ValueRef::Real(n) if n.is_finite() => unix_time(n as i64),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok().and_then(parse_time_str),
        _ => None,
    }
}

fn unix_time(raw: i64) -> Option<SystemTime> {
    if raw <= 0 {
        return None;
    }
    let duration = if raw >= 100_000_000_000 {
        Duration::from_millis(raw as u64)
    } else {
        Duration::from_secs(raw as u64)
    };
    UNIX_EPOCH.checked_add(duration)
}

fn parse_time_str(raw: &str) -> Option<SystemTime> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(dt.into());
    }
    // Go 的 SQLite 时间常见格式："2026-11-28 15:41:04.753241+00:00"（日期和时间之间是空格）。
    if let Some((date, rest)) = text.split_once(' ') {
        let rfc = format!("{date}T{rest}");
        if let Ok(dt) = DateTime::parse_from_rfc3339(&rfc) {
            return Some(dt.into());
        }
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f") {
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc);
        return Some(dt.into());
    }
    text.parse::<i64>().ok().and_then(unix_time)
}

/// 判断 Antigravity 的 `workspace_uris`（JSON 数组，元素为 `file://` URI 或路径）是否包含目标文件夹。
fn workspace_uris_match(raw: &str, keys: &FolderKeys) -> bool {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|uri| file_uri_to_path(uri).or_else(|| Some(PathBuf::from(uri))))
        .any(|path| keys.matches(&path))
}

/// 把 `file://` URI 解码成本地路径（处理 `%20`、中文 percent-encoding、Windows 盘符前的 `/`）。
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .trim()
        .strip_prefix("file://")
        .or_else(|| uri.trim().strip_prefix("FILE://"))?;
    let rest = rest
        .strip_prefix("localhost/")
        .or_else(|| rest.strip_prefix("LOCALHOST/"))
        .map(|tail| format!("/{tail}"))
        .unwrap_or_else(|| rest.to_string());
    let decoded = percent_decode(&rest)?;
    if let Some(after_slash) = decoded.strip_prefix('/') {
        let bytes = after_slash.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Some(PathBuf::from(after_slash));
        }
        return Some(PathBuf::from(decoded));
    }
    // `file://server/share/path` -> UNC 路径 `\\server\share\path`。
    if !decoded.is_empty() {
        return Some(PathBuf::from(format!("\\\\{}", decoded.replace('/', "\\"))));
    }
    None
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 目标文件夹的归一化键，用于不区分分隔符、末尾斜杠和 Windows 盘符大小写地比较路径。
struct FolderKeys {
    lexical: String,
    canonical: Option<String>,
}

impl FolderKeys {
    fn new(folder: &Path) -> Self {
        let lexical = normalize_path_key(folder);
        let canonical = dunce::canonicalize(folder)
            .ok()
            .map(|p| normalize_path_key(&p))
            .filter(|key| key != &lexical);
        Self { lexical, canonical }
    }

    fn matches(&self, candidate: &Path) -> bool {
        let key = normalize_path_key(candidate);
        if key == self.lexical || self.canonical.as_deref() == Some(key.as_str()) {
            return true;
        }
        if let Ok(canon) = dunce::canonicalize(candidate) {
            let canon_key = normalize_path_key(&canon);
            return canon_key == self.lexical
                || self.canonical.as_deref() == Some(canon_key.as_str());
        }
        false
    }
}

fn normalize_path_key(path: &Path) -> String {
    let raw = dunce::simplified(path).to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let mut normalized = stripped.replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        let bytes = normalized.as_bytes();
        // 保留 Windows 盘符根路径 `C:/`。
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        normalized.pop();
    }
    let is_windows_drive = {
        let bytes = normalized.as_bytes();
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    };
    if cfg!(windows) || is_windows_drive {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

/// 标题只要一行：空白并成一个空格，太长截断。
fn clean(text: &str) -> Option<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    let mut chars = line.chars();
    let short: String = chars.by_ref().take(TITLE_CHARS).collect();
    Some(if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    })
}

/// 列表右边的时间：今天的写时分，今年的写月日，更早的写年月日。
pub fn conversation_time(modified: SystemTime, now: DateTime<Local>) -> String {
    let time: DateTime<Local> = modified.into();
    if time.date_naive() == now.date_naive() {
        time.format("%H:%M").to_string()
    } else if time.year() == now.year() {
        time.format("%m-%d").to_string()
    } else {
        time.format("%Y-%m-%d").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn write(dir: &Path, id: &str, lines: &[&str], modified: SystemTime) {
        let file = dir.join(format!("{id}.jsonl"));
        std::fs::write(&file, lines.join("\n")).unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn a_folder_is_named_the_way_claude_code_names_it() {
        assert_eq!(
            claude_project_name(Path::new(r"E:\vibe\ssh")),
            "E--vibe-ssh"
        );
        assert_eq!(
            claude_project_name(Path::new("/home/qi/my.app")),
            "-home-qi-my-app"
        );
    }

    #[test]
    fn conversations_are_listed_newest_first_with_the_best_title_they_have() {
        let config = tempfile::tempdir().unwrap();
        let folder = Path::new(r"E:\vibe\ssh");
        assert!(claude_conversations(config.path(), folder).is_empty());

        let dir = config.path().join("projects").join("E--vibe-ssh");
        std::fs::create_dir_all(dir.join("a-subfolder")).unwrap();
        let at =
            |minutes: u64| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(minutes * 60);
        let user = |text: &str| {
            format!(r#"{{"type":"user","message":{{"role":"user","content":"{text}"}}}}"#)
        };
        let first = user("<command-name>/clear</command-name>");
        // JSON 里的换行是 `\n` 转义。
        let second = user(r"  修一下\n 登录页  ");
        write(&dir, "first-prompt", &[&first, &second], at(10));
        write(
            &dir,
            "titled",
            &[
                &user("早先的问题"),
                r#"{"type":"last-prompt","lastPrompt":"最后一句"}"#,
                r#"{"type":"custom-title","customTitle":"旧标题"}"#,
                r#"{"type":"custom-title","customTitle":"新标题"}"#,
                r#"{"type":"assistant","message":{}}"#,
            ],
            at(30),
        );
        write(
            &dir,
            "last-prompt",
            &[r#"{"type":"last-prompt","lastPrompt":"只有最后一句"}"#],
            at(20),
        );
        write(&dir, "empty", &[r#"{"type":"system"}"#], at(40));

        let listed = claude_conversations(config.path(), folder);
        let seen: Vec<(&str, &str)> = listed
            .iter()
            .map(|it| (it.id.as_str(), it.title.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("titled", "新标题"),
                ("last-prompt", "只有最后一句"),
                ("first-prompt", "修一下 登录页"),
            ],
            "空会话不列；最近的在前"
        );
        assert_eq!(listed[0].modified, at(30));

        // 删除会话文件或留下 0 字节文件后，不再出现在列表里。
        std::fs::remove_file(dir.join("last-prompt.jsonl")).unwrap();
        std::fs::write(dir.join("zero-byte.jsonl"), "").unwrap();
        let after_delete: Vec<String> = claude_conversations(config.path(), folder)
            .into_iter()
            .map(|it| it.id)
            .collect();
        assert_eq!(after_delete, ["titled", "first-prompt"]);
    }

    #[test]
    fn antigravity_conversations_filter_by_workspace_and_skip_subagents() {
        let config = tempfile::tempdir().unwrap();
        let folder = Path::new(r"E:\vibe\工作 目录");
        assert!(antigravity_conversations(config.path(), folder).is_empty());

        let conv_dir = config.path().join("conversations");
        std::fs::create_dir_all(&conv_dir).unwrap();
        for name in [
            "older.pb",
            "newest.db",
            "subagent.db",
            "other-folder.db",
            "empty.db",
            // 仅剩伴随 WAL 文件（本体已删）不算存在。
            "deleted.db-wal",
        ] {
            std::fs::write(conv_dir.join(name), "data").unwrap();
        }
        // 0 字节的空本体文件也不算有效会话。
        std::fs::write(conv_dir.join("zero.db"), "").unwrap();

        let db = Connection::open(config.path().join("conversation_summaries.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                last_modified_time DATETIME NOT NULL,
                workspace_uris TEXT NOT NULL,
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
        let insert = "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";
        db.execute(
            insert,
            (
                "older",
                "",
                "用预览当标题",
                "2026-11-27 10:00:00+00:00",
                r#"["file:///E:/vibe/%E5%B7%A5%E4%BD%9C%20%E7%9B%AE%E5%BD%95"]"#,
                "",
                0,
            ),
        )
        .unwrap();
        db.execute(
            insert,
            (
                "newest",
                "最近一次",
                "预览",
                "2026-11-28 15:41:04.753241+00:00",
                r#"["file:///e:/vibe/工作 目录"]"#,
                "",
                0,
            ),
        )
        .unwrap();
        db.execute(
            insert,
            (
                "deleted",
                "已被外部清理工具删除的会话",
                "",
                "2026-11-29 04:00:00+00:00",
                r#"["file:///E:/vibe/工作 目录"]"#,
                "",
                0,
            ),
        )
        .unwrap();
        db.execute(
            insert,
            (
                "zero",
                "空文件会话",
                "",
                "2026-11-29 03:30:00+00:00",
                r#"["file:///E:/vibe/工作 目录"]"#,
                "",
                0,
            ),
        )
        .unwrap();
        db.execute(
            insert,
            (
                "subagent",
                "子任务",
                "",
                "2026-11-29 01:00:00+00:00",
                r#"["file:///E:/vibe/工作 目录"]"#,
                "newest",
                1,
            ),
        )
        .unwrap();
        db.execute(
            insert,
            (
                "other-folder",
                "别的目录",
                "",
                "2026-11-29 02:00:00+00:00",
                r#"["file:///E:/vibe/other"]"#,
                "",
                0,
            ),
        )
        .unwrap();
        db.execute(
            insert,
            (
                "empty",
                "   ",
                "",
                "2026-11-29 03:00:00+00:00",
                r#"["file:///E:/vibe/工作 目录"]"#,
                "",
                0,
            ),
        )
        .unwrap();
        drop(db);

        let listed = antigravity_conversations(config.path(), folder);
        let seen: Vec<(&str, &str)> = listed
            .iter()
            .map(|it| (it.id.as_str(), it.title.as_str()))
            .collect();
        assert_eq!(
            seen,
            [("newest", "最近一次"), ("older", "用预览当标题")],
            "按目录过滤、最近的在前、子 Agent、空会话和本体已删的索引记录不列"
        );
    }

    #[test]
    fn codex_conversations_combine_rollouts_index_and_sqlite() {
        let config = tempfile::tempdir().unwrap();
        let folder = Path::new(r"E:\vibe\MicaTerm");
        assert!(codex_conversations(config.path(), folder).is_empty());

        let day = config.path().join("sessions").join("2026").join("11").join("28");
        std::fs::create_dir_all(&day).unwrap();
        let at = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);

        // 1. 普通 rollout：带 Windows `\\?\` 前缀、跳过 `<environment_context>` 取真正用户提问。
        write(
            &day,
            "rollout-2026-11-28T10-00-00-id-rollout",
            &[
                r#"{"type":"session_meta","payload":{"id":"id-rollout","cwd":"\\\\?\\E:\\vibe\\MicaTerm"}}"#,
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>win</environment_context>"}]}}"#,
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"  修一下 agy 续聊  "}}"#,
            ],
            at(1_795_800_100),
        );

        // 2. 在 session_index.jsonl 里改过名的会话：取最后一次改的名字；并混入已删会话的残留索引。
        write(
            &day,
            "rollout-2026-11-28T11-00-00-id-renamed",
            &[
                r#"{"type":"session_meta","payload":{"id":"id-renamed","cwd":"e:/vibe/micaterm/"}}"#,
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"原始提问"}}"#,
            ],
            at(1_795_800_300),
        );
        std::fs::write(
            config.path().join("session_index.jsonl"),
            concat!(
                r#"{"id":"id-renamed","thread_name":"旧名字"}"#,
                "\n",
                r#"{"id":"id-renamed","thread_name":"新名字"}"#,
                "\n",
                r#"{"id":"id-deleted","thread_name":"已删会话"}"#,
                "\n",
            ),
        )
        .unwrap();

        // 3. 别的目录和已归档会话都不列。
        write(
            &day,
            "rollout-2026-11-28T12-00-00-id-other",
            &[
                r#"{"type":"session_meta","payload":{"id":"id-other","cwd":"E:\\vibe\\other"}}"#,
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"别的项目"}}"#,
            ],
            at(1_795_800_500),
        );
        write(
            &day,
            "rollout-2026-11-28T12-30-00-id-archived",
            &[
                r#"{"type":"session_meta","payload":{"id":"id-archived","cwd":"E:\\vibe\\MicaTerm"}}"#,
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"已归档"}}"#,
            ],
            at(1_795_800_600),
        );

        // 4. state_5.sqlite：标记 id-archived 归档；id-sqlite 指向真实存在的 rollout 文件；
        // id-deleted 指向已删除的文件（不应出现）。
        let external_rollout = config.path().join("custom-rollout.jsonl");
        std::fs::write(&external_rollout, "{}\n").unwrap();
        let missing_rollout = config.path().join("deleted-rollout.jsonl");
        let db = Connection::open(config.path().join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                cwd TEXT NOT NULL,
                title TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                archived INTEGER NOT NULL DEFAULT 0,
                rollout_path TEXT NOT NULL DEFAULT ''
            );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            ("id-archived", r"E:\vibe\MicaTerm", "已归档", 1_795_800_600i64, 1, ""),
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (
                "id-sqlite",
                r"E:\vibe\MicaTerm",
                "来自 SQLite 的会话",
                1_795_800_200i64,
                0,
                external_rollout.to_string_lossy().as_ref(),
            ),
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (
                "id-deleted",
                r"E:\vibe\MicaTerm",
                "已删除文件的残留索引",
                1_795_800_900i64,
                0,
                missing_rollout.to_string_lossy().as_ref(),
            ),
        )
        .unwrap();
        drop(db);

        let listed = codex_conversations(config.path(), folder);
        let seen: Vec<(&str, &str)> = listed
            .iter()
            .map(|it| (it.id.as_str(), it.title.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("id-renamed", "新名字"),
                ("id-sqlite", "来自 SQLite 的会话"),
                ("id-rollout", "修一下 agy 续聊"),
            ],
            "本体文件已删的索引记录不列"
        );
    }

    #[test]
    fn a_long_title_is_cut_to_one_short_line() {
        let long = "字".repeat(100);
        let title = clean(&long).unwrap();
        assert_eq!(title.chars().count(), TITLE_CHARS + 1);
        assert!(title.ends_with('…'));
        assert_eq!(clean(" \n "), None);
    }

    #[test]
    fn the_time_is_as_short_as_it_can_be() {
        let now = Local.with_ymd_and_hms(2026, 11, 16, 18, 0, 0).unwrap();
        let at = |y, m, d, h, min| -> SystemTime {
            Local.with_ymd_and_hms(y, m, d, h, min, 0).unwrap().into()
        };
        assert_eq!(conversation_time(at(2026, 11, 16, 9, 5), now), "09:05");
        assert_eq!(conversation_time(at(2026, 11, 15, 23, 0), now), "11-15");
        assert_eq!(conversation_time(at(2025, 3, 1, 8, 0), now), "2025-03-01");
    }
}
