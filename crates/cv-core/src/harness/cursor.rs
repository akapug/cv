//! Cursor IDE adapter — chat/composer history in VS Code-style `state.vscdb` (SQLite).
//!
//! See `docs/FORMATS.md`. Cursor stores conversations across two SQLite databases:
//!
//!   * **Global:** `<AppSupport>/Cursor/User/globalStorage/state.vscdb`. Newer Cursor keeps the
//!     actual chat/composer content here, in a `cursorDiskKV(key TEXT, value BLOB)` table:
//!       - `composerData:<composerId>` — one row per composer/chat thread (metadata: `name`,
//!         `createdAt`, `lastUpdatedAt`, `unifiedMode`, `_v`, plus either an inline `conversation`
//!         array (older `_v`) or a `fullConversationHeadersOnly` list of `{bubbleId,type}` pointers
//!         (newer `_v`)).
//!       - `bubbleId:<composerId>:<bubbleId>` — one row per message ("bubble"): `type` (1=user,
//!         2=assistant), `text`, `richText` (Lexical JSON), `thinking:{text}`, `toolFormerData`
//!         (a tool call+result), `tokenCount:{inputTokens,outputTokens}`.
//!   * **Per-workspace:** `<AppSupport>/Cursor/User/workspaceStorage/<hash>/state.vscdb`, with a
//!     sibling `workspace.json` giving the workspace folder URI (= the cwd). Its `ItemTable` has
//!     `composer.composerData` → `{allComposers:[{composerId,name,createdAt,lastUpdatedAt,...}]}`
//!     which links composerIds to that workspace (and hence a cwd). Older Cursor stored chat blobs
//!     in the workspace DB itself (e.g. `workbench.panel.aichat.view.aichat.chatdata`).
//!
//! Strategy: build a composerId→cwd map by scanning every workspace's `composer.composerData`,
//! then enumerate every global `composerData:` thread. Threads not linked to any workspace (common:
//! ~20% on the dev machine) are still surfaced, just with `cwd = None`. The legacy in-workspace
//! `aichat.chatdata` shape is also parsed when present so old installs aren't dropped.
//!
//! Tolerance: Cursor is closed-source and the schema churns across versions (`_v` 1..=10+ seen on
//! one machine). Anything absent is skipped gracefully — a missing table, key, or field never
//! panics and never fails the whole session.

use super::{Adapter, EmitResult};
use crate::emit::EmitOptions;
use crate::ir::*;
use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub struct Cursor {
    /// `<AppSupport>/Cursor/User` if it exists.
    user_dir: Option<PathBuf>,
}

impl Cursor {
    pub fn new() -> Self {
        // CURSOR_USER_DIR overrides the platform default (used by tests / non-mac).
        let user_dir = std::env::var_os("CURSOR_USER_DIR")
            .map(PathBuf::from)
            .or_else(default_user_dir)
            .filter(|p| p.exists());
        Cursor { user_dir }
    }

    fn global_db(&self) -> Option<PathBuf> {
        self.user_dir
            .as_ref()
            .map(|d| d.join("globalStorage").join("state.vscdb"))
            .filter(|p| p.exists())
    }

    fn workspace_dirs(&self) -> Vec<PathBuf> {
        let Some(ws_root) = self
            .user_dir
            .as_ref()
            .map(|d| d.join("workspaceStorage"))
            .filter(|p| p.exists())
        else {
            return vec![];
        };
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&ws_root) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.push(p);
                }
            }
        }
        out
    }
}

/// Default macOS/Linux/Windows location of `Cursor/User`.
fn default_user_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    #[cfg(target_os = "macos")]
    let base = home.join("Library/Application Support");
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData/Roaming"));
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    Some(base.join("Cursor").join("User"))
}

impl Default for Cursor {
    fn default() -> Self {
        Self::new()
    }
}

fn open_ro(path: &Path) -> Result<Connection> {
    // immutable so we never lock the user's live DB or get blocked by the WAL.
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening {}", path.display()))
}

impl Adapter for Cursor {
    fn harness(&self) -> Harness {
        Harness::Cursor
    }

    fn storage_root(&self) -> Option<PathBuf> {
        self.global_db().or_else(|| self.user_dir.clone())
    }

    fn discover(&self) -> Result<Vec<SessionRef>> {
        let mut out = Vec::new();
        // Map composerId -> cwd by scanning every workspace's composer.composerData. Also collect
        // metadata fallbacks (name/created) and legacy in-workspace chat threads.
        let cwd_map = self.build_cwd_map();

        if let Some(db) = self.global_db() {
            if let Ok(conn) = open_ro(&db) {
                discover_global(&conn, &db, &cwd_map, &mut out);
            }
        }

        // Legacy: old Cursor kept chat blobs inside the workspace DB itself.
        for ws in self.workspace_dirs() {
            let db = ws.join("state.vscdb");
            if !db.exists() {
                continue;
            }
            let cwd = workspace_cwd(&ws);
            if let Ok(conn) = open_ro(&db) {
                discover_legacy_workspace(&conn, &db, cwd.as_deref(), &mut out);
            }
        }
        Ok(out)
    }

    fn parse(&self, r: &SessionRef) -> Result<Session> {
        // `path` is the DB the thread lives in. Legacy refs carry a `legacy:` id prefix.
        let conn = open_ro(&r.path)?;
        if let Some(legacy_id) = r.id.strip_prefix("legacy:") {
            return parse_legacy(&conn, r, legacy_id);
        }
        parse_global(&conn, r)
    }

    fn emit(&self, session: &Session, out_dir: &Path) -> Result<EmitResult> {
        emit(session, out_dir, &EmitOptions::default())
    }

    fn can_emit(&self) -> bool {
        true
    }
}

impl Cursor {
    /// composerId -> cwd, harvested from every workspace's `composer.composerData.allComposers`.
    fn build_cwd_map(&self) -> HashMap<String, PathBuf> {
        let mut map = HashMap::new();
        for ws in self.workspace_dirs() {
            let db = ws.join("state.vscdb");
            if !db.exists() {
                continue;
            }
            let Some(cwd) = workspace_cwd(&ws) else {
                continue;
            };
            let Ok(conn) = open_ro(&db) else { continue };
            let Some(raw) = item_table_get(&conn, "composer.composerData") else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if let Some(all) = v.get("allComposers").and_then(Value::as_array) {
                for c in all {
                    if let Some(id) = c.get("composerId").and_then(Value::as_str) {
                        map.entry(id.to_string()).or_insert_with(|| cwd.clone());
                    }
                }
            }
        }
        map
    }
}

/// Read a single ItemTable value (TEXT or BLOB) as a UTF-8 string.
fn item_table_get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
        // value may be stored as TEXT or BLOB depending on version.
        match row.get::<_, String>(0) {
            Ok(s) => Ok(s),
            Err(_) => row
                .get::<_, Vec<u8>>(0)
                .map(|b| String::from_utf8_lossy(&b).into_owned()),
        }
    })
    .ok()
}

/// Read a cursorDiskKV value as a UTF-8 string.
fn disk_kv_get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM cursorDiskKV WHERE key = ?1",
        [key],
        |row| match row.get::<_, String>(0) {
            Ok(s) => Ok(s),
            Err(_) => row
                .get::<_, Vec<u8>>(0)
                .map(|b| String::from_utf8_lossy(&b).into_owned()),
        },
    )
    .ok()
}

/// Resolve the cwd for a workspace dir from its sibling `workspace.json` `folder` URI.
fn workspace_cwd(ws: &Path) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(ws.join("workspace.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    // `folder` is a single-root folder URI; multi-root workspaces use `workspace` (a .json path) —
    // we only resolve the simple single-folder case to a cwd.
    let uri = v.get("folder").and_then(Value::as_str)?;
    file_uri_to_path(uri)
}

/// `file:///Users/x/p%20q` -> `/Users/x/p q`. Returns None for non-file URIs.
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // Drop an authority component if present (file://host/path); keep the leading '/'.
    let path = match rest.find('/') {
        Some(0) => rest,
        Some(i) => &rest[i..],
        None => rest,
    };
    Some(PathBuf::from(percent_decode(path)))
}

/// Minimal percent-decoder (Cursor URIs use %XX for spaces etc.).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn ms_to_dt(ms: i64) -> Option<chrono::DateTime<Utc>> {
    if ms <= 0 {
        return None;
    }
    Utc.timestamp_millis_opt(ms).single()
}

// ---------------------------------------------------------------------------
// Global (cursorDiskKV) format
// ---------------------------------------------------------------------------

fn discover_global(
    conn: &Connection,
    db: &Path,
    cwd_map: &HashMap<String, PathBuf>,
    out: &mut Vec<SessionRef>,
) {
    // Bail quietly if this DB has no cursorDiskKV table (older layout).
    let mut stmt = match conn.prepare("SELECT key, value FROM cursorDiskKV WHERE key LIKE 'composerData:%'")
    {
        Ok(s) => s,
        Err(_) => return,
    };
    let rows = stmt.query_map([], |row| {
        let key: String = row.get(0)?;
        let value: String = match row.get::<_, String>(1) {
            Ok(s) => s,
            Err(_) => row
                .get::<_, Vec<u8>>(1)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default(),
        };
        Ok((key, value))
    });
    let Ok(rows) = rows else { return };

    for (key, value) in rows.flatten() {
        let Some(composer_id) = key.strip_prefix("composerData:") else {
            continue;
        };
        let Ok(d) = serde_json::from_str::<Value>(&value) else {
            continue;
        };
        let count = conversation_len(&d);
        // Skip threads that have no messages at all (Cursor leaves empty composer shells around).
        if count == 0 {
            continue;
        }
        let created = d.get("createdAt").and_then(Value::as_i64);
        let updated = d
            .get("lastUpdatedAt")
            .and_then(Value::as_i64)
            .or(created);
        let title = d
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| crate::ir::truncate(s, 80));
        out.push(SessionRef {
            id: composer_id.to_string(),
            harness: Harness::Cursor,
            path: db.to_path_buf(),
            cwd: cwd_map.get(composer_id).cloned(),
            title,
            created_at: created.and_then(ms_to_dt),
            updated_at: updated.and_then(ms_to_dt),
            message_count: count,
        });
    }
}

/// Number of messages in a composerData record, across both shapes.
fn conversation_len(d: &Value) -> usize {
    if let Some(h) = d
        .get("fullConversationHeadersOnly")
        .and_then(Value::as_array)
    {
        return h.len();
    }
    d.get("conversation")
        .and_then(Value::as_array)
        .map(|c| c.len())
        .unwrap_or(0)
}

fn parse_global(conn: &Connection, r: &SessionRef) -> Result<Session> {
    let key = format!("composerData:{}", r.id);
    let raw = disk_kv_get(conn, &key)
        .with_context(|| format!("composerData:{} not found", r.id))?;
    let d: Value = serde_json::from_str(&raw).context("composerData JSON")?;

    let created = d.get("createdAt").and_then(Value::as_i64);
    let updated = d.get("lastUpdatedAt").and_then(Value::as_i64).or(created);
    let title = d
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| r.title.clone());

    let mut session = Session {
        id: r.id.clone(),
        harness: Harness::Cursor,
        cwd: r.cwd.clone(),
        title,
        created_at: created.and_then(ms_to_dt).or(r.created_at),
        updated_at: updated.and_then(ms_to_dt).or(r.updated_at),
        model: None,
        git: None,
        messages: Vec::new(),
        source_path: Some(r.path.clone()),
        extra: serde_json::Map::new(),
    };
    // Note: the composer's `unifiedMode` (chat/agent/edit) has no home on the IR Session (no
    // free-form Session.extra). Each bubble's own `unifiedMode` is preserved in Message.extra
    // instead. See the report for the proposed Session.extra addition.

    // Newer shape: headers point at external bubble rows. Older shape: inline conversation array.
    if let Some(headers) = d
        .get("fullConversationHeadersOnly")
        .and_then(Value::as_array)
    {
        for h in headers {
            let Some(bubble_id) = h.get("bubbleId").and_then(Value::as_str) else {
                continue;
            };
            let bkey = format!("bubbleId:{}:{}", r.id, bubble_id);
            let Some(braw) = disk_kv_get(conn, &bkey) else {
                continue;
            };
            let Ok(bv) = serde_json::from_str::<Value>(&braw) else {
                continue;
            };
            if let Some(m) = bubble_to_message(&bv) {
                session.messages.push(m);
            }
        }
    } else if let Some(conv) = d.get("conversation").and_then(Value::as_array) {
        for bv in conv {
            if let Some(m) = bubble_to_message(bv) {
                session.messages.push(m);
            }
        }
    }

    // Session model: prefer the latest assistant message's model, else the composer's modelConfig.
    session.model = session
        .messages
        .iter()
        .rev()
        .find_map(|m| m.model.clone())
        .or_else(|| {
            d.pointer("/modelConfig/modelName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    Ok(session)
}

/// Convert one Cursor "bubble" (message) object into an IR [`Message`].
/// `type`: 1 = user, 2 = assistant. Returns None for an entirely empty bubble.
fn bubble_to_message(b: &Value) -> Option<Message> {
    let btype = b.get("type").and_then(Value::as_i64).unwrap_or(0);
    let role = match btype {
        1 => Role::User,
        2 => Role::Assistant,
        _ => Role::Assistant,
    };
    let mut m = Message::new(role);
    m.id = b
        .get("bubbleId")
        .and_then(Value::as_str)
        .map(str::to_string);

    // Thinking block (assistant): {text: "..."} (and sometimes signature).
    if let Some(th) = b.get("thinking") {
        let text = th
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let signature = th
            .get("signature")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty());
        if !text.is_empty() || signature.is_some() {
            m.content.push(Block::Thinking {
                text,
                signature,
                encrypted: None,
                redacted: false,
            });
        }
    }

    // Primary text. Fall back to richText (Lexical JSON) if `text` is empty.
    let text = b.get("text").and_then(Value::as_str).unwrap_or("");
    if !text.is_empty() {
        m.content.push(Block::Text {
            text: text.to_string(),
        });
    } else if let Some(rt) = b.get("richText") {
        if let Some(extracted) = lexical_plain_text(rt) {
            if !extracted.trim().is_empty() {
                m.content.push(Block::Text { text: extracted });
            }
        }
    }

    // A tool call + its result, stored together in `toolFormerData`.
    if let Some(tf) = b.get("toolFormerData") {
        push_tool_former(&mut m, tf);
    }

    // Model on assistant bubbles: `modelInfo.modelName` (newer) or a bare `modelType`/`model`.
    if let Some(model) = b
        .pointer("/modelInfo/modelName")
        .or_else(|| b.get("modelType"))
        .or_else(|| b.get("model"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        m.model = Some(model.to_string());
    }
    if let Some(tc) = b.get("tokenCount") {
        let input = tc.get("inputTokens").and_then(Value::as_u64);
        let output = tc.get("outputTokens").and_then(Value::as_u64);
        if input.is_some() || output.is_some() {
            m.usage = Some(Usage {
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: None,
                cache_creation_tokens: None,
            });
        }
    }
    if let Some(mode) = b.get("unifiedMode").and_then(Value::as_str) {
        if !mode.is_empty() {
            m.extra
                .insert("unifiedMode".into(), Value::String(mode.to_string()));
        }
    }

    (!m.content.is_empty() || !m.extra.is_empty()).then_some(m)
}

/// `toolFormerData` carries a single tool invocation and (usually) its result:
/// `{name, toolCallId, params|rawArgs (JSON string), result (JSON string), status, error}`.
fn push_tool_former(m: &mut Message, tf: &Value) {
    let name = tf
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    let id = tf
        .get("toolCallId")
        .and_then(Value::as_str)
        .or_else(|| tf.get("modelCallId").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    // Arguments: prefer the model-issued `rawArgs`, fall back to normalized `params`.
    let input = tf
        .get("rawArgs")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .or_else(|| {
            tf.get("params")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
        })
        .or_else(|| tf.get("params").cloned())
        .unwrap_or(Value::Null);
    let tool_name = name.clone();
    m.content.push(Block::ToolUse {
        id: id.clone(),
        name,
        input,
    });

    // Result: a JSON string (or nested obj) plus a status/error flag.
    let status = tf.get("status").and_then(Value::as_str).unwrap_or("");
    let is_error = status.eq_ignore_ascii_case("error")
        || tf.get("error").map(|e| !e.is_null()).unwrap_or(false);
    let result_text = tf
        .get("result")
        .and_then(|r| match r {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
        })
        .or_else(|| {
            tf.get("error").and_then(|e| match e {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            })
        });
    if let Some(content) = result_text {
        m.content.push(Block::ToolResult {
            tool_use_id: id,
            content,
            is_error,
            tool_name: Some(tool_name),
            status: (!status.is_empty()).then(|| status.to_string()),
            details: None,
        });
    }
}

/// Extract concatenated plain text from a Lexical editor-state JSON tree (Cursor's `richText`).
/// The tree is `{root:{children:[{children:[{text,type:"text"},...]}]}}`. Best-effort; returns
/// None if it doesn't look like a Lexical state.
fn lexical_plain_text(rt: &Value) -> Option<String> {
    // richText may be either a JSON object or a JSON-encoded string.
    let owned;
    let v = if let Some(s) = rt.as_str() {
        owned = serde_json::from_str::<Value>(s).ok()?;
        &owned
    } else {
        rt
    };
    let root = v.get("root")?;
    let mut out = String::new();
    collect_lexical_text(root, &mut out);
    (!out.is_empty()).then_some(out)
}

fn collect_lexical_text(node: &Value, out: &mut String) {
    if let Some(t) = node.get("text").and_then(Value::as_str) {
        out.push_str(t);
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for (i, child) in children.iter().enumerate() {
            collect_lexical_text(child, out);
            // paragraph break between top-level block children
            if i + 1 < children.len() && child.get("children").is_some() {
                out.push('\n');
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Legacy in-workspace format (`workbench.panel.aichat.view.aichat.chatdata`)
// ---------------------------------------------------------------------------

/// Legacy key holding an array of chat tabs in the workspace ItemTable.
const LEGACY_CHAT_KEY: &str = "workbench.panel.aichat.view.aichat.chatdata";

fn discover_legacy_workspace(
    conn: &Connection,
    db: &Path,
    cwd: Option<&Path>,
    out: &mut Vec<SessionRef>,
) {
    let Some(raw) = item_table_get(conn, LEGACY_CHAT_KEY) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    let Some(tabs) = v.get("tabs").and_then(Value::as_array) else {
        return;
    };
    for tab in tabs {
        let Some(tab_id) = tab.get("tabId").and_then(Value::as_str) else {
            continue;
        };
        let bubbles = tab.get("bubbles").and_then(Value::as_array);
        let count = bubbles.map(|b| b.len()).unwrap_or(0);
        if count == 0 {
            continue;
        }
        let title = tab
            .get("chatTitle")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| crate::ir::truncate(s, 80));
        out.push(SessionRef {
            id: format!("legacy:{tab_id}"),
            harness: Harness::Cursor,
            path: db.to_path_buf(),
            cwd: cwd.map(Path::to_path_buf),
            title,
            created_at: None,
            updated_at: None,
            message_count: count,
        });
    }
}

fn parse_legacy(conn: &Connection, r: &SessionRef, tab_id: &str) -> Result<Session> {
    let raw = item_table_get(conn, LEGACY_CHAT_KEY).context("legacy chatdata not found")?;
    let v: Value = serde_json::from_str(&raw).context("legacy chatdata JSON")?;
    let tabs = v
        .get("tabs")
        .and_then(Value::as_array)
        .context("legacy chatdata has no tabs")?;
    let tab = tabs
        .iter()
        .find(|t| t.get("tabId").and_then(Value::as_str) == Some(tab_id))
        .with_context(|| format!("legacy tab {tab_id} not found"))?;

    let title = tab
        .get("chatTitle")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| r.title.clone());
    let mut session = Session {
        id: r.id.clone(),
        harness: Harness::Cursor,
        cwd: r.cwd.clone(),
        title,
        created_at: r.created_at,
        updated_at: r.updated_at,
        model: None,
        git: None,
        messages: Vec::new(),
        source_path: Some(r.path.clone()),
        extra: serde_json::Map::new(),
    };
    if let Some(bubbles) = tab.get("bubbles").and_then(Value::as_array) {
        for b in bubbles {
            if let Some(m) = legacy_bubble_to_message(b) {
                session.messages.push(m);
            }
        }
    }
    Ok(session)
}

/// Legacy bubbles use a string `type` ("user"/"ai") and a `text` field.
fn legacy_bubble_to_message(b: &Value) -> Option<Message> {
    let role = match b.get("type").and_then(Value::as_str) {
        Some("user") => Role::User,
        Some("ai") | Some("assistant") => Role::Assistant,
        _ => Role::Assistant,
    };
    let mut m = Message::new(role);
    if let Some(text) = b.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        m.content.push(Block::Text {
            text: text.to_string(),
        });
    }
    (!m.content.is_empty()).then_some(m)
}

// ---------------------------------------------------------------------------
// Emit (IR -> cursorDiskKV)
// ---------------------------------------------------------------------------
//
// Writes the newer `fullConversationHeadersOnly` + external `bubbleId:` shape into the global
// `state.vscdb`. `out_dir` is resolved generously: the `state.vscdb` file itself, its parent
// (`globalStorage/`), the `User/` dir, or any directory (which gets `globalStorage/state.vscdb`
// appended). When the session carries a cwd we also best-effort link the composer into an
// existing matching `workspaceStorage/<hash>/` entry so Cursor/cv recover the cwd; if no workspace
// matches we still emit globally (the thread just surfaces with `cwd = None`).

/// A tool result collected up front so assistant bubbles can embed call+result together in
/// `toolFormerData` (Cursor's shape — the IR keeps them on separate turns).
struct PendingResult {
    content: String,
    is_error: bool,
    tool_name: Option<String>,
    status: Option<String>,
}

fn dt_ms(t: Option<DateTime<Utc>>) -> i64 {
    t.map(|d| d.timestamp_millis()).unwrap_or(0)
}

/// Resolve which `state.vscdb` to write.
fn resolve_db_path(out_dir: &Path) -> PathBuf {
    if out_dir
        .file_name()
        .map(|n| n == "state.vscdb")
        .unwrap_or(false)
    {
        return out_dir.to_path_buf();
    }
    let direct = out_dir.join("state.vscdb");
    if direct.exists() {
        return direct;
    }
    out_dir.join("globalStorage").join("state.vscdb")
}

/// Characters left unescaped in a `file://` URI path (everything else %XX-encoded).
const FILE_URI_ENCODE_SET: &AsciiSet = &CONTROLS.add(b' ').add(b'%').add(b'?').add(b'#');

/// `/a/b c` -> `file:///a/b%20c` (inverse of [`file_uri_to_path`]).
fn path_to_file_uri(p: &Path) -> String {
    let s = p.to_string_lossy();
    let encoded = utf8_percent_encode(&s, FILE_URI_ENCODE_SET).to_string();
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

/// Plain display text for a bubble: text blocks plus file/image placeholders. Thinking, tool
/// calls and results are carried in their own fields, not in `text`.
fn bubble_text(m: &Message) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for b in &m.content {
        match b {
            Block::Text { text } => parts.push(text.clone()),
            Block::File { path, source, .. } => parts.push(format!(
                "[file: {}]",
                path.as_deref().or(source.as_deref()).unwrap_or("?")
            )),
            Block::Image { .. } => parts.push("[image]".into()),
            _ => {}
        }
    }
    let s = parts.join("\n");
    (!s.trim().is_empty()).then_some(s)
}

/// Build the `toolFormerData` object for one tool call (+ its result when known).
fn tool_former_data(
    name: &str,
    id: &str,
    input: &Value,
    result: Option<&PendingResult>,
) -> Value {
    let mut tf = Map::new();
    tf.insert("name".into(), json!(name));
    tf.insert("toolCallId".into(), json!(id));
    // `params` is a JSON-encoded string in the wild; the parser also accepts a bare object.
    let args = serde_json::to_string(input).unwrap_or_else(|_| "{}".into());
    tf.insert("params".into(), json!(args));
    match result {
        Some(r) => {
            tf.insert("result".into(), json!(r.content));
            let status = r
                .status
                .clone()
                .unwrap_or_else(|| {
                    if r.is_error { "error".into() } else { "completed".into() }
                });
            tf.insert("status".into(), json!(status));
            if r.is_error {
                tf.insert("error".into(), json!(r.content));
            }
        }
        None => {
            tf.insert("status".into(), json!("completed"));
        }
    }
    Value::Object(tf)
}

/// Emit `session` into Cursor's global `state.vscdb` under `out_dir`. See module docs for the
/// accepted `out_dir` shapes. Returns the DB path and the new composer id.
pub fn emit(session: &Session, out_dir: &Path, opts: &EmitOptions) -> Result<EmitResult> {
    let composer_id = opts
        .new_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let db_path = resolve_db_path(out_dir);
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let conn = Connection::open(&db_path)
        .with_context(|| format!("opening {}", db_path.display()))?;
    // `IF NOT EXISTS` keeps this safe against a real Cursor DB (which already has the table)
    // and against a fresh dry-run DB.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
    )
    .context("creating cursorDiskKV")?;

    // Timestamps (ms since epoch, Cursor's unit).
    let created_ms = dt_ms(session.created_at.or(session.updated_at)).max(1);
    let updated_ms = dt_ms(session.updated_at.or(session.created_at)).max(created_ms);

    // Index tool results by tool_use_id up front: Cursor folds call+result into one bubble.
    let mut results: HashMap<String, PendingResult> = HashMap::new();
    for m in &session.messages {
        for b in &m.content {
            if let Block::ToolResult {
                tool_use_id,
                content,
                is_error,
                tool_name,
                status,
                ..
            } = b
            {
                results.entry(tool_use_id.clone()).or_insert(PendingResult {
                    content: content.clone(),
                    is_error: *is_error,
                    tool_name: tool_name.clone(),
                    status: status.clone(),
                });
            }
        }
    }

    // Build bubbles: (bubble_id, bubble_type, json_value). bubble_type 1=user, 2=assistant.
    let mut bubbles: Vec<(String, i64, Value)> = Vec::new();
    let mut consumed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut next_ts = created_ms;
    let push_bubble = |bubbles: &mut Vec<(String, i64, Value)>,
                          btype: i64,
                          ts: i64,
                          fields: Map<String, Value>| {
        let bubble_id = Uuid::new_v4().to_string();
        let mut v = Map::new();
        v.insert("bubbleId".into(), json!(bubble_id));
        v.insert("type".into(), json!(btype));
        v.insert("createdAt".into(), json!(ts));
        for (k, val) in fields {
            v.insert(k, val);
        }
        bubbles.push((bubble_id, btype, Value::Object(v)));
    };

    for m in &session.messages {
        // Cursor has no standalone system turn; skip (same policy as the Claude emitter).
        if m.role == Role::System {
            continue;
        }
        let ts = dt_ms(m.timestamp).max(1);
        next_ts = next_ts.max(ts);
        match m.role {
            Role::User => {
                let Some(text) = bubble_text(m) else { continue };
                let mut fields = Map::new();
                fields.insert("text".into(), json!(text));
                push_bubble(&mut bubbles, 1, ts, fields);
            }
            Role::Assistant => {
                // Main bubble: thinking + text + model + usage.
                let mut fields = Map::new();
                if let Some(text) = bubble_text(m) {
                    fields.insert("text".into(), json!(text));
                }
                let thinking_text: String = m
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        Block::Thinking { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .filter(|t| !t.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if !thinking_text.is_empty() {
                    fields.insert("thinking".into(), json!({ "text": thinking_text }));
                }
                let model = m.model.as_ref().or(session.model.as_ref());
                if let Some(model) = model {
                    fields.insert(
                        "modelInfo".into(),
                        json!({ "modelName": model }),
                    );
                }
                if let Some(u) = &m.usage {
                    if u.input_tokens.is_some() || u.output_tokens.is_some() {
                        fields.insert(
                            "tokenCount".into(),
                            json!({
                                "inputTokens": u.input_tokens,
                                "outputTokens": u.output_tokens,
                            }),
                        );
                    }
                }
                if let Some(mode) = m
                    .extra
                    .get("unifiedMode")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    fields.insert("unifiedMode".into(), json!(mode));
                }
                // Skip an assistant bubble that would carry nothing at all.
                if !fields.is_empty() {
                    push_bubble(&mut bubbles, 2, ts, fields);
                }
                // One bubble per tool call, result folded in when known.
                for b in &m.content {
                    if let Block::ToolUse { id, name, input } = b {
                        consumed.insert(id.clone());
                        let result = results.get(id);
                        let mut fields = Map::new();
                        fields.insert(
                            "toolFormerData".into(),
                            tool_former_data(name, id, input, result),
                        );
                        if let Some(mode) = m
                            .extra
                            .get("unifiedMode")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            fields.insert("unifiedMode".into(), json!(mode));
                        }
                        push_bubble(&mut bubbles, 2, ts, fields);
                    }
                }
            }
            Role::Tool | Role::System => {
                // System turns are skipped above; Tool results were folded into the assistant's
                // toolFormerData, so nothing is emitted here unless a result never matched a
                // ToolUse (handled in the orphan pass below).
            }
        }
    }

    // Orphan tool results (no matching ToolUse anywhere): keep them visible as bubbles.
    for (id, r) in &results {
        if consumed.contains(id) {
            continue;
        }
        let name = r.tool_name.clone().unwrap_or_else(|| "tool".into());
        let mut fields = Map::new();
        fields.insert(
            "toolFormerData".into(),
            tool_former_data(&name, id, &Value::Null, Some(r)),
        );
        push_bubble(&mut bubbles, 2, updated_ms, fields);
    }

    // composerData record: metadata + ordered headers pointing at the bubbles.
    let title = session
        .title
        .clone()
        .or_else(|| session.first_user_text())
        .map(|s| crate::ir::truncate(&s, 80))
        .unwrap_or_else(|| "Imported session".into());
    let mut cd = Map::new();
    cd.insert("composerId".into(), json!(composer_id));
    cd.insert("name".into(), json!(title));
    cd.insert("createdAt".into(), json!(created_ms));
    cd.insert("lastUpdatedAt".into(), json!(updated_ms.max(next_ts)));
    cd.insert("unifiedMode".into(), json!("agent"));
    cd.insert("_v".into(), json!(3));
    if let Some(model) = session.model.as_ref().filter(|s| !s.is_empty()) {
        cd.insert("modelConfig".into(), json!({ "modelName": model }));
    }
    cd.insert(
        "fullConversationHeadersOnly".into(),
        Value::Array(
            bubbles
                .iter()
                .map(|(bid, btype, _)| json!({ "bubbleId": bid, "type": btype }))
                .collect(),
        ),
    );
    let cd_json = serde_json::to_string(&Value::Object(cd))?;

    conn.execute(
        "INSERT OR REPLACE INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
        params![format!("composerData:{composer_id}"), cd_json],
    )
    .context("inserting composerData")?;
    for (bid, _, bjson) in &bubbles {
        conn.execute(
            "INSERT OR REPLACE INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            params![
                format!("bubbleId:{composer_id}:{bid}"),
                serde_json::to_string(bjson)?
            ],
        )
        .context("inserting bubble")?;
    }

    // Best-effort workspace link so the thread recovers its cwd in cv/Cursor listings.
    // `new_cwd` (a `port --to-dir` override) wins over the recorded cwd, mirroring
    // `emit::effective_cwd`.
    if let Some(cwd) = opts.new_cwd.clone().or_else(|| session.cwd.clone()) {
        if let Some(user_dir) = db_path
            .parent()
            .filter(|p| p.file_name().map(|n| n == "globalStorage").unwrap_or(false))
            .and_then(|p| p.parent())
        {
            if let Err(e) = link_workspace(
                user_dir,
                &composer_id,
                &title,
                &cwd,
                created_ms,
                updated_ms,
            ) {
                eprintln!("cv: cursor emit: workspace link skipped ({e:#})");
            }
        }
    }

    Ok(EmitResult {
        path: db_path,
        new_id: composer_id.clone(),
        resume_hint: Some(format!(
            "open in Cursor — composer {composer_id} appears in chat history"
        )),
    })
}

/// Link `composer_id` into the `composer.composerData.allComposers` of whichever
/// `workspaceStorage/<hash>/` belongs to `cwd`. Best-effort: returns Err when no matching
/// workspace exists or the write fails (caller downgrades to a warning).
fn link_workspace(
    user_dir: &Path,
    composer_id: &str,
    name: &str,
    cwd: &Path,
    created_ms: i64,
    updated_ms: i64,
) -> Result<()> {
    let ws_root = user_dir.join("workspaceStorage");
    let want_uri = path_to_file_uri(cwd);
    let mut matched = None;
    if let Ok(rd) = std::fs::read_dir(&ws_root) {
        for e in rd.flatten() {
            let ws = e.path();
            if !ws.is_dir() {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(ws.join("workspace.json")) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if v.get("folder").and_then(Value::as_str) == Some(want_uri.as_str()) {
                matched = Some(ws);
                break;
            }
        }
    }
    let Some(ws) = matched else {
        anyhow::bail!("no workspaceStorage entry for {}", cwd.display());
    };
    let db = ws.join("state.vscdb");
    let conn = Connection::open(&db).with_context(|| format!("opening {}", db.display()))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ItemTable (key TEXT PRIMARY KEY, value BLOB);",
    )
    .context("creating ItemTable")?;

    let mut data = item_table_get(&conn, "composer.composerData")
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({ "allComposers": [] }));
    if !data.is_object() {
        data = json!({ "allComposers": [] });
    }
    if data.get("allComposers").and_then(Value::as_array).is_none() {
        data["allComposers"] = Value::Array(Vec::new());
    }
    let all = data["allComposers"].as_array_mut().expect("allComposers array");
    if all.iter().any(|c| {
        c.get("composerId").and_then(Value::as_str) == Some(composer_id)
    }) {
        return Ok(());
    }
    all.push(json!({
        "composerId": composer_id,
        "name": name,
        "createdAt": created_ms,
        "lastUpdatedAt": updated_ms,
    }));
    conn.execute(
        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?1, ?2)",
        params!["composer.composerData", serde_json::to_string(&data)?],
    )
    .context("writing composer.composerData")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an in-memory state.vscdb resembling the global cursorDiskKV layout.
    fn mk_global() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value BLOB);
             CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
        )
        .unwrap();
        conn
    }

    fn put(conn: &Connection, key: &str, value: &str) {
        conn.execute(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![key, value],
        )
        .unwrap();
    }

    fn sref(id: &str) -> SessionRef {
        SessionRef {
            id: id.into(),
            harness: Harness::Cursor,
            path: PathBuf::from(":memory:"),
            cwd: None,
            title: None,
            created_at: None,
            updated_at: None,
            message_count: 0,
        }
    }

    #[test]
    fn parses_headers_only_with_external_bubbles() {
        let conn = mk_global();
        let cid = "comp-1";
        put(
            &conn,
            &format!("composerData:{cid}"),
            r#"{"composerId":"comp-1","name":"My Chat","createdAt":1700000000000,"lastUpdatedAt":1700000050000,"unifiedMode":"agent","_v":3,
                "fullConversationHeadersOnly":[{"bubbleId":"b1","type":1},{"bubbleId":"b2","type":2}]}"#,
        );
        put(
            &conn,
            &format!("bubbleId:{cid}:b1"),
            r#"{"bubbleId":"b1","type":1,"text":"How do I write a test?"}"#,
        );
        put(
            &conn,
            &format!("bubbleId:{cid}:b2"),
            r#"{"bubbleId":"b2","type":2,"text":"Here is how.","thinking":{"text":"let me think"},
                "tokenCount":{"inputTokens":10,"outputTokens":5},
                "toolFormerData":{"name":"run_terminal_cmd","toolCallId":"t1","status":"completed",
                  "rawArgs":"{\"command\":\"cargo test\"}","result":"{\"output\":\"ok\"}"}}"#,
        );

        let mut out = Vec::new();
        let map = HashMap::new();
        discover_global(&conn, Path::new(":memory:"), &map, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "comp-1");
        assert_eq!(out[0].title.as_deref(), Some("My Chat"));
        assert_eq!(out[0].message_count, 2);
        assert!(out[0].created_at.is_some());

        let s = parse_global(&conn, &sref(cid)).unwrap();
        assert_eq!(s.title.as_deref(), Some("My Chat"));
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].role, Role::User);
        assert_eq!(s.messages[0].text().as_deref(), Some("How do I write a test?"));

        let a = &s.messages[1];
        assert_eq!(a.role, Role::Assistant);
        // thinking block present
        assert!(a.content.iter().any(|b| matches!(b, Block::Thinking { text, .. } if text == "let me think")));
        // text block present
        assert_eq!(a.text().as_deref(), Some("Here is how."));
        // tool use + result
        let tu = a.content.iter().find_map(|b| match b {
            Block::ToolUse { name, input, id } => Some((name.clone(), input.clone(), id.clone())),
            _ => None,
        });
        let (name, input, tid) = tu.expect("tool use");
        assert_eq!(name, "run_terminal_cmd");
        assert_eq!(tid, "t1");
        assert_eq!(input.get("command").and_then(Value::as_str), Some("cargo test"));
        assert!(a.content.iter().any(|b| matches!(b, Block::ToolResult { tool_use_id, content, is_error, .. }
            if tool_use_id == "t1" && content.contains("ok") && !is_error)));
        // usage mapped
        assert_eq!(a.usage.as_ref().unwrap().input_tokens, Some(10));
        assert_eq!(a.usage.as_ref().unwrap().output_tokens, Some(5));
    }

    #[test]
    fn extracts_model_from_bubble_and_composer() {
        let conn = mk_global();
        let cid = "comp-model";
        put(
            &conn,
            &format!("composerData:{cid}"),
            r#"{"composerId":"comp-model","_v":3,"modelConfig":{"modelName":"gpt-5","maxMode":true},
                "fullConversationHeadersOnly":[{"bubbleId":"b1","type":2}]}"#,
        );
        put(
            &conn,
            &format!("bubbleId:{cid}:b1"),
            r#"{"bubbleId":"b1","type":2,"text":"answer","modelInfo":{"modelName":"claude-4.5-sonnet-thinking"}}"#,
        );
        let s = parse_global(&conn, &sref(cid)).unwrap();
        // Per-message model from modelInfo.modelName; session model prefers the assistant's.
        assert_eq!(s.messages[0].model.as_deref(), Some("claude-4.5-sonnet-thinking"));
        assert_eq!(s.model.as_deref(), Some("claude-4.5-sonnet-thinking"));
    }

    #[test]
    fn session_model_falls_back_to_composer_config() {
        let conn = mk_global();
        let cid = "comp-cfg";
        put(
            &conn,
            &format!("composerData:{cid}"),
            r#"{"composerId":"comp-cfg","_v":3,"modelConfig":{"modelName":"gpt-5"},
                "fullConversationHeadersOnly":[{"bubbleId":"b1","type":1}]}"#,
        );
        put(&conn, &format!("bubbleId:{cid}:b1"), r#"{"bubbleId":"b1","type":1,"text":"hi"}"#);
        let s = parse_global(&conn, &sref(cid)).unwrap();
        assert_eq!(s.model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn parses_inline_conversation_old_shape() {
        let conn = mk_global();
        let cid = "comp-old";
        put(
            &conn,
            &format!("composerData:{cid}"),
            r#"{"composerId":"comp-old","createdAt":1700000000000,"_v":1,
                "conversation":[{"bubbleId":"x1","type":1,"text":"hi"},{"bubbleId":"x2","type":2,"text":"hello"}]}"#,
        );
        let mut out = Vec::new();
        let map = HashMap::new();
        discover_global(&conn, Path::new(":memory:"), &map, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].message_count, 2);
        // no name -> title falls back to None at discover; label() uses first user text.
        assert!(out[0].title.is_none());

        let s = parse_global(&conn, &sref(cid)).unwrap();
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].text().as_deref(), Some("hi"));
        assert_eq!(s.messages[1].text().as_deref(), Some("hello"));
    }

    #[test]
    fn empty_thread_is_skipped_in_discover() {
        let conn = mk_global();
        put(
            &conn,
            "composerData:empty",
            r#"{"composerId":"empty","_v":1,"conversation":[]}"#,
        );
        let mut out = Vec::new();
        let map = HashMap::new();
        discover_global(&conn, Path::new(":memory:"), &map, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn richtext_fallback_when_text_empty() {
        let conn = mk_global();
        let cid = "comp-rt";
        put(
            &conn,
            &format!("composerData:{cid}"),
            r#"{"composerId":"comp-rt","_v":3,"fullConversationHeadersOnly":[{"bubbleId":"b1","type":1}]}"#,
        );
        // text empty, richText holds a Lexical tree.
        put(
            &conn,
            &format!("bubbleId:{cid}:b1"),
            r#"{"bubbleId":"b1","type":1,"text":"","richText":"{\"root\":{\"children\":[{\"children\":[{\"text\":\"from rich text\",\"type\":\"text\"}],\"type\":\"paragraph\"}],\"type\":\"root\"}}"}"#,
        );
        let s = parse_global(&conn, &sref(cid)).unwrap();
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].text().as_deref(), Some("from rich text"));
    }

    #[test]
    fn tool_error_marks_result_as_error() {
        let conn = mk_global();
        let cid = "comp-err";
        put(
            &conn,
            &format!("composerData:{cid}"),
            r#"{"composerId":"comp-err","_v":3,"fullConversationHeadersOnly":[{"bubbleId":"b1","type":2}]}"#,
        );
        put(
            &conn,
            &format!("bubbleId:{cid}:b1"),
            r#"{"bubbleId":"b1","type":2,"text":"oops",
                "toolFormerData":{"name":"read_file","toolCallId":"t9","status":"error","params":"{\"path\":\"/x\"}","error":"not found"}}"#,
        );
        let s = parse_global(&conn, &sref(cid)).unwrap();
        let tr = s.messages[0].content.iter().find_map(|b| match b {
            Block::ToolResult { content, is_error, .. } => Some((content.clone(), *is_error)),
            _ => None,
        });
        let (content, is_error) = tr.expect("tool result");
        assert!(is_error);
        assert!(content.contains("not found"));
    }

    #[test]
    fn missing_table_does_not_panic() {
        // A DB with no cursorDiskKV table at all (older layout) must yield no rows, not error.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE ItemTable (key TEXT, value BLOB)", []).unwrap();
        let mut out = Vec::new();
        let map = HashMap::new();
        discover_global(&conn, Path::new(":memory:"), &map, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn legacy_workspace_chatdata() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value BLOB)", [])
            .unwrap();
        let blob = r#"{"tabs":[{"tabId":"tab-1","chatTitle":"Old Tab",
            "bubbles":[{"type":"user","text":"legacy question"},{"type":"ai","text":"legacy answer"}]}]}"#;
        conn.execute(
            "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
            rusqlite::params![LEGACY_CHAT_KEY, blob],
        )
        .unwrap();

        let mut out = Vec::new();
        discover_legacy_workspace(&conn, Path::new(":memory:"), Some(Path::new("/tmp/proj")), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "legacy:tab-1");
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/tmp/proj")));
        assert_eq!(out[0].message_count, 2);

        let mut r = sref("legacy:tab-1");
        r.cwd = Some(PathBuf::from("/tmp/proj"));
        let s = parse_legacy(&conn, &r, "tab-1").unwrap();
        assert_eq!(s.title.as_deref(), Some("Old Tab"));
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].role, Role::User);
        assert_eq!(s.messages[0].text().as_deref(), Some("legacy question"));
        assert_eq!(s.messages[1].role, Role::Assistant);
    }

    #[test]
    fn file_uri_decoding() {
        assert_eq!(
            file_uri_to_path("file:///Users/x/proj"),
            Some(PathBuf::from("/Users/x/proj"))
        );
        assert_eq!(
            file_uri_to_path("file:///Users/x/Application%20Support"),
            Some(PathBuf::from("/Users/x/Application Support"))
        );
        assert_eq!(file_uri_to_path("vscode-remote://foo/bar"), None);
    }

    // -----------------------------------------------------------------
    // emit
    // -----------------------------------------------------------------

    fn temp_user_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("cv-cursor-emit-{}", Uuid::new_v4()));
        fs::create_dir_all(d.join("globalStorage")).unwrap();
        d
    }

    fn sample_ir_session() -> Session {
        let mut user = Message::new(Role::User);
        user.content.push(Block::Text {
            text: "fix the flaky test".into(),
        });
        let mut asst = Message::new(Role::Assistant);
        asst.model = Some("claude-test".into());
        asst.content.push(Block::Thinking {
            text: "look at the test".into(),
            signature: None,
            encrypted: None,
            redacted: false,
        });
        asst.content.push(Block::Text {
            text: "On it.".into(),
        });
        asst.content.push(Block::ToolUse {
            id: "call_1".into(),
            name: "run_shell".into(),
            input: json!({ "cmd": "cargo test" }),
        });
        let mut tool = Message::new(Role::Tool);
        tool.content.push(Block::ToolResult {
            tool_use_id: "call_1".into(),
            content: "1 failed".into(),
            is_error: true,
            tool_name: Some("run_shell".into()),
            status: Some("error".into()),
            details: None,
        });
        let mut sys = Message::new(Role::System);
        sys.content.push(Block::Text {
            text: "you are helpful".into(),
        });
        Session {
            id: "src".into(),
            harness: Harness::Claude,
            cwd: Some(PathBuf::from("/tmp/proj")),
            title: Some("fix flaky".into()),
            created_at: Some(Utc::now()),
            updated_at: Some(Utc::now()),
            model: Some("claude-test".into()),
            git: None,
            messages: vec![sys, user, asst, tool],
            source_path: None,
            extra: serde_json::Map::new(),
        }
    }

    #[test]
    fn emit_writes_composer_and_bubbles_that_reparse() {
        let user_dir = temp_user_dir();
        let session = sample_ir_session();
        let res = emit(&session, &user_dir, &EmitOptions::default()).unwrap();
        assert!(res.path.ends_with("state.vscdb"));
        assert!(!res.new_id.is_empty());

        // discover_global sees the thread; parse_global round-trips the content.
        let conn = open_ro(&res.path).unwrap();
        let mut out = Vec::new();
        discover_global(&conn, &res.path, &HashMap::new(), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, res.new_id);
        assert_eq!(out[0].title.as_deref(), Some("fix flaky"));
        // user + assistant-text + assistant-tool bubbles = 3 (system skipped).
        assert_eq!(out[0].message_count, 3);

        let parsed = parse_global(&conn, &sref(&res.new_id)).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("fix flaky"));
        assert_eq!(parsed.messages.len(), 3);
        assert_eq!(parsed.messages[0].role, Role::User);
        assert_eq!(
            parsed.messages[0].text().as_deref(),
            Some("fix the flaky test")
        );
        // assistant text bubble
        assert!(parsed
            .messages
            .iter()
            .any(|m| m.text().as_deref() == Some("On it.")));
        // tool call + folded error result on one assistant message
        let tool_msg = parsed
            .messages
            .iter()
            .find(|m| {
                m.content.iter().any(|b| matches!(b, Block::ToolUse { name, .. } if name == "run_shell"))
            })
            .expect("tool message");
        assert!(tool_msg.content.iter().any(|b| matches!(
            b,
            Block::ToolResult { tool_use_id, is_error, content, .. }
                if tool_use_id == "call_1" && *is_error && content.contains("1 failed")
        )));
        // thinking survived
        assert!(parsed.messages.iter().any(|m| m
            .content
            .iter()
            .any(|b| matches!(b, Block::Thinking { text, .. } if text == "look at the test"))));
        let _ = fs::remove_dir_all(&user_dir);
    }

    #[test]
    fn emit_accepts_state_vscdb_path_directly() {
        let user_dir = temp_user_dir();
        let db = user_dir.join("globalStorage").join("state.vscdb");
        let session = sample_ir_session();
        let res = emit(&session, &db, &EmitOptions::default()).unwrap();
        assert_eq!(res.path, db);
        let _ = fs::remove_dir_all(&user_dir);
    }

    #[test]
    fn emit_links_matching_workspace_for_cwd() {
        let user_dir = temp_user_dir();
        let cwd = PathBuf::from("/tmp/cv-emit-ws");
        // Fabricate a workspaceStorage entry whose folder URI matches cwd.
        let ws = user_dir.join("workspaceStorage").join("abc123");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("workspace.json"),
            format!(r#"{{"folder":"{}"}}"#, path_to_file_uri(&cwd)),
        )
        .unwrap();
        let ws_conn = Connection::open(ws.join("state.vscdb")).unwrap();
        ws_conn
            .execute_batch("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value BLOB);")
            .unwrap();
        drop(ws_conn);

        let mut session = sample_ir_session();
        session.cwd = Some(cwd.clone());
        let res = emit(&session, &user_dir, &EmitOptions::default()).unwrap();

        let conn = Connection::open(ws.join("state.vscdb")).unwrap();
        let raw = item_table_get(&conn, "composer.composerData").expect("composerData written");
        let v: Value = serde_json::from_str(&raw).unwrap();
        let all = v["allComposers"].as_array().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0]["composerId"].as_str().unwrap(), res.new_id);
        assert_eq!(all[0]["name"].as_str().unwrap(), "fix flaky");
        let _ = fs::remove_dir_all(&user_dir);
    }

    #[test]
    fn emit_without_matching_workspace_still_succeeds() {
        let user_dir = temp_user_dir();
        let session = sample_ir_session(); // cwd /tmp/proj, no workspaceStorage entry
        let res = emit(&session, &user_dir, &EmitOptions::default()).unwrap();
        assert!(res.path.exists());
        let _ = fs::remove_dir_all(&user_dir);
    }

    #[test]
    fn path_to_file_uri_roundtrips() {
        let p = PathBuf::from("/tmp/some dir/with%percent");
        let uri = path_to_file_uri(&p);
        assert_eq!(file_uri_to_path(&uri), Some(p));
    }
}
