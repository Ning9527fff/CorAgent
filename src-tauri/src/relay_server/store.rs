use crate::relay_protocol::{
    validate_handle, AuthResponse, CreateRoomRequest, JoinRoomRequest, LoginRequest,
    RegisterRequest, RoomSummary, UserProfile,
};
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Number of iterated SHA-256 rounds applied with a 16-byte per-user random salt.
const PASSWORD_HASH_ROUNDS: usize = 10_000;

/// Default Bearer session validity window (30 days in seconds).
const SESSION_TTL_SECS: i64 = 30 * 24 * 3600;

/// Maximum idle SQLite connections retained per RelayStore instance.
const MAX_IDLE_CONNECTIONS: usize = 8;

/// Unambiguous 32-character alphabet for 8-character room invite codes.
const INVITE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

pub(super) struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "bad_request",
            message: message.into(),
        }
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: message.into(),
        }
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: "forbidden",
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "not_found",
            message: message.into(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "conflict",
            message: message.into(),
        }
    }

    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
            message: format!("服务内部存储操作失败：{error}。"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({
                "error": self.message,
                "code": self.code,
                "message": self.message,
            })),
        )
            .into_response()
    }
}

pub(super) struct PooledRelayConn {
    conn: Option<Connection>,
    pool: Arc<Mutex<Vec<Connection>>>,
}

impl Deref for PooledRelayConn {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("relay connection already taken")
    }
}

impl DerefMut for PooledRelayConn {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().expect("relay connection already taken")
    }
}

impl Drop for PooledRelayConn {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if !conn.is_autocommit() {
                return;
            }
            if let Ok(mut idle) = self.pool.lock() {
                if idle.len() < MAX_IDLE_CONNECTIONS {
                    idle.push(conn);
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct RelayStore {
    path: PathBuf,
    pool: Arc<Mutex<Vec<Connection>>>,
}

impl RelayStore {
    /// Opens or initializes the standalone SQLite store for `agentcrew-relay`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("无法创建 Relay 数据库目录：{e}"))?;
            }
        }
        let store = Self {
            path,
            pool: Arc::new(Mutex::new(Vec::new())),
        };
        let conn = store.connect().map_err(|e| e.message)?;
        conn.execute_batch(RELAY_SCHEMA_SQL)
            .map_err(|e| format!("初始化 Relay 数据库表结构失败：{e}"))?;
        ensure_presence_columns(&conn)
            .map_err(|e| format!("升级 Relay 数据库状态字段失败：{e}"))?;
        Ok(store)
    }

    pub(super) fn connect(&self) -> Result<PooledRelayConn, ApiError> {
        let cached = self
            .pool
            .lock()
            .map_err(|e| ApiError::internal(e.to_string()))?
            .pop();
        if let Some(conn) = cached {
            return Ok(PooledRelayConn {
                conn: Some(conn),
                pool: self.pool.clone(),
            });
        }
        let conn = Connection::open(&self.path).map_err(ApiError::internal)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .map_err(ApiError::internal)?;
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(ApiError::internal)?;
        conn.busy_timeout(Duration::from_secs(10))
            .map_err(ApiError::internal)?;
        Ok(PooledRelayConn {
            conn: Some(conn),
            pool: self.pool.clone(),
        })
    }

    pub(super) fn register(&self, req: RegisterRequest) -> Result<AuthResponse, ApiError> {
        let handle = validate_handle(&req.handle).map_err(ApiError::bad_request)?;
        if req.password.chars().count() < 6 || req.password.len() > 256 {
            return Err(ApiError::bad_request("密码长度需在 6–256 个字符之间。"));
        }
        let trimmed_name = req.display_name.trim();
        let display_name = if trimmed_name.is_empty() {
            handle.clone()
        } else if trimmed_name.chars().count() > 64 {
            return Err(ApiError::bad_request("显示名称不能超过 64 个字符。"));
        } else {
            trimmed_name.to_owned()
        };

        let salt = random_salt_16();
        let salt_hex = hex_encode(&salt);
        let password_hash = derive_password_hash(&req.password, &salt);
        let user_id = uuid::Uuid::new_v4().to_string();
        let raw_token = generate_bearer_token();
        let token_hash = sha256_hex(&raw_token);
        let expires_at = now_epoch() + SESSION_TTL_SECS;

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ApiError::internal)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM relay_users WHERE handle = ?1",
                params![&handle],
                |r| r.get(0),
            )
            .optional()
            .map_err(ApiError::internal)?;
        if exists.is_some() {
            return Err(ApiError::conflict("该账号标识已被注册。"));
        }
        tx.execute(
            "INSERT INTO relay_users(user_id, handle, display_name, password_salt, password_hash)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![&user_id, &handle, &display_name, &salt_hex, &password_hash],
        )
        .map_err(ApiError::internal)?;
        tx.execute(
            "INSERT INTO relay_sessions(token_hash, user_id, expires_at) VALUES(?1, ?2, ?3)",
            params![&token_hash, &user_id, expires_at],
        )
        .map_err(ApiError::internal)?;
        tx.commit().map_err(ApiError::internal)?;

        Ok(AuthResponse {
            user_id,
            handle,
            display_name,
            auth_token: raw_token,
        })
    }

    pub(super) fn login(&self, req: LoginRequest) -> Result<AuthResponse, ApiError> {
        let handle = req.handle.trim().to_ascii_lowercase();
        let conn = self.connect()?;
        let row: Option<(String, String, String, String)> = conn
            .query_row(
                "SELECT user_id, display_name, password_salt, password_hash
                 FROM relay_users WHERE handle = ?1",
                params![&handle],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(ApiError::internal)?;
        let Some((user_id, display_name, salt_hex, expected_hash)) = row else {
            return Err(ApiError::unauthorized("账号或密码错误。"));
        };
        let salt = decode_salt_16(&salt_hex).ok_or_else(|| ApiError::internal("盐值格式损坏"))?;
        let candidate_hash = derive_password_hash(&req.password, &salt);
        if !constant_time_eq(candidate_hash.as_bytes(), expected_hash.as_bytes()) {
            return Err(ApiError::unauthorized("账号或密码错误。"));
        }

        let raw_token = generate_bearer_token();
        let token_hash = sha256_hex(&raw_token);
        let expires_at = now_epoch() + SESSION_TTL_SECS;
        conn.execute(
            "INSERT INTO relay_sessions(token_hash, user_id, expires_at) VALUES(?1, ?2, ?3)",
            params![&token_hash, &user_id, expires_at],
        )
        .map_err(ApiError::internal)?;

        Ok(AuthResponse {
            user_id,
            handle,
            display_name,
            auth_token: raw_token,
        })
    }

    pub(super) fn authenticate(&self, raw_token: &str) -> Result<UserProfile, ApiError> {
        let token_hash = sha256_hex(raw_token);
        let now = now_epoch();
        let conn = self.connect()?;
        let profile = conn
            .query_row(
                "SELECT u.user_id, u.handle, u.display_name
                 FROM relay_sessions s
                 JOIN relay_users u ON u.user_id = s.user_id
                 WHERE s.token_hash = ?1 AND s.expires_at > ?2",
                params![&token_hash, now],
                |r| {
                    Ok(UserProfile {
                        user_id: r.get(0)?,
                        handle: r.get(1)?,
                        display_name: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(ApiError::internal)?;
        profile.ok_or_else(|| ApiError::unauthorized("登录会话无效或已过期，请重新登录。"))
    }

    pub(super) fn logout(&self, raw_token: &str) -> Result<(), ApiError> {
        let token_hash = sha256_hex(raw_token);
        let conn = self.connect()?;
        let removed = conn
            .execute(
                "DELETE FROM relay_sessions WHERE token_hash = ?1",
                params![&token_hash],
            )
            .map_err(ApiError::internal)?;
        if removed == 0 {
            return Err(ApiError::unauthorized("登录会话无效或已注销。"));
        }
        Ok(())
    }

    pub(super) fn create_room(
        &self,
        user: &UserProfile,
        req: CreateRoomRequest,
    ) -> Result<RoomSummary, ApiError> {
        let name = req.name.trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err(ApiError::bad_request(
                "协作房间名称长度需在 1–80 个字符之间。",
            ));
        }
        let raw_mode = req.mode.trim();
        let mode = if raw_mode.is_empty() {
            "collaboration"
        } else {
            raw_mode
        };
        let room_id = uuid::Uuid::new_v4().to_string();

        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ApiError::internal)?;
        let invite_code = allocate_unique_invite_code(&tx)?;
        tx.execute(
            "INSERT INTO relay_rooms(room_id, name, mode, creator_user_id, creator_handle, invite_code)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![&room_id, name, mode, &user.user_id, &user.handle, &invite_code],
        )
        .map_err(ApiError::internal)?;
        tx.execute(
            "INSERT INTO relay_room_members(room_id, user_id, role) VALUES(?1, ?2, 'creator')",
            params![&room_id, &user.user_id],
        )
        .map_err(ApiError::internal)?;
        tx.commit().map_err(ApiError::internal)?;

        Ok(RoomSummary {
            room_id,
            name: name.to_owned(),
            mode: mode.to_owned(),
            creator_handle: user.handle.clone(),
            invite_code,
            role: "creator".to_owned(),
            member_count: 1,
        })
    }

    pub(super) fn list_rooms(&self, user: &UserProfile) -> Result<Vec<RoomSummary>, ApiError> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare(
                "SELECT r.room_id, r.name, r.mode, r.creator_handle, r.invite_code, m.role,
                        (SELECT COUNT(*) FROM relay_room_members c WHERE c.room_id = r.room_id)
                 FROM relay_room_members m
                 JOIN relay_rooms r ON r.room_id = m.room_id
                 WHERE m.user_id = ?1
                 ORDER BY m.joined_at ASC, r.room_id ASC",
            )
            .map_err(ApiError::internal)?;
        let rows = stmt
            .query_map(params![&user.user_id], |r| {
                Ok(RoomSummary {
                    room_id: r.get(0)?,
                    name: r.get(1)?,
                    mode: r.get(2)?,
                    creator_handle: r.get(3)?,
                    invite_code: r.get(4)?,
                    role: r.get(5)?,
                    member_count: r.get(6)?,
                })
            })
            .map_err(ApiError::internal)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(ApiError::internal)?);
        }
        Ok(out)
    }

    pub(super) fn join_room(
        &self,
        user: &UserProfile,
        req: JoinRoomRequest,
    ) -> Result<RoomSummary, ApiError> {
        let code = req.invite_code.trim().to_ascii_uppercase();
        if code.is_empty() {
            return Err(ApiError::bad_request("邀请码不能为空。"));
        }
        let mut conn = self.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ApiError::internal)?;
        let room_id: Option<String> = tx
            .query_row(
                "SELECT room_id FROM relay_rooms WHERE invite_code = ?1",
                params![&code],
                |r| r.get(0),
            )
            .optional()
            .map_err(ApiError::internal)?;
        let Some(room_id) = room_id else {
            return Err(ApiError::not_found("邀请码无效或协作房间不存在。"));
        };
        tx.execute(
            "INSERT OR IGNORE INTO relay_room_members(room_id, user_id, role)
             VALUES(?1, ?2, 'member')",
            params![&room_id, &user.user_id],
        )
        .map_err(ApiError::internal)?;
        let summary = tx
            .query_row(
                "SELECT r.room_id, r.name, r.mode, r.creator_handle, r.invite_code, m.role,
                        (SELECT COUNT(*) FROM relay_room_members c WHERE c.room_id = r.room_id)
                 FROM relay_rooms r
                 JOIN relay_room_members m ON m.room_id = r.room_id AND m.user_id = ?2
                 WHERE r.room_id = ?1",
                params![&room_id, &user.user_id],
                |r| {
                    Ok(RoomSummary {
                        room_id: r.get(0)?,
                        name: r.get(1)?,
                        mode: r.get(2)?,
                        creator_handle: r.get(3)?,
                        invite_code: r.get(4)?,
                        role: r.get(5)?,
                        member_count: r.get(6)?,
                    })
                },
            )
            .map_err(ApiError::internal)?;
        tx.commit().map_err(ApiError::internal)?;
        Ok(summary)
    }
}

pub(super) fn require_room_member(
    conn: &Connection,
    room_id: &str,
    user_id: &str,
) -> Result<String, ApiError> {
    conn.query_row(
        "SELECT role FROM relay_room_members WHERE room_id = ?1 AND user_id = ?2",
        params![room_id, user_id],
        |r| r.get(0),
    )
    .optional()
    .map_err(ApiError::internal)?
    .ok_or_else(|| ApiError::forbidden("无权访问该协作房间。"))
}

fn allocate_unique_invite_code(conn: &Connection) -> Result<String, ApiError> {
    for _ in 0..16 {
        let bytes = random_bytes_32();
        let code: String = bytes[..8]
            .iter()
            .map(|b| INVITE_ALPHABET[(b & 0x1f) as usize] as char)
            .collect();
        let taken: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM relay_rooms WHERE invite_code = ?1",
                params![&code],
                |r| r.get(0),
            )
            .optional()
            .map_err(ApiError::internal)?;
        if taken.is_none() {
            return Ok(code);
        }
    }
    Err(ApiError::internal("无法生成唯一房间邀请码"))
}

pub(super) fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn random_bytes_32() -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(uuid::Uuid::new_v4().as_bytes());
    hasher.update(uuid::Uuid::new_v4().as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn random_salt_16() -> [u8; 16] {
    let bytes = random_bytes_32();
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&bytes[..16]);
    salt
}

fn generate_bearer_token() -> String {
    format!("acr_{}", hex_encode(&random_bytes_32()))
}

fn sha256_hex(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    hex_encode(&digest)
}

fn derive_password_hash(password: &str, salt: &[u8; 16]) -> String {
    let mut digest = {
        let mut hasher = Sha256::new();
        hasher.update(salt);
        hasher.update(password.as_bytes());
        hasher.finalize()
    };
    for _ in 1..PASSWORD_HASH_ROUNDS {
        let mut hasher = Sha256::new();
        hasher.update(salt);
        hasher.update(digest);
        digest = hasher.finalize();
    }
    hex_encode(&digest)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_salt_16(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (idx, slot) in out.iter_mut().enumerate() {
        let slice = hex.get(idx * 2..idx * 2 + 2)?;
        *slot = u8::from_str_radix(slice, 16).ok()?;
    }
    Some(out)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Adds the optional presence state columns to databases created by older
/// Relay builds. Existing rows keep NULL, which clients treat as unknown.
fn ensure_presence_columns(conn: &Connection) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare("PRAGMA table_info(relay_room_agents)")?;
    let columns = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    if !columns.iter().any(|c| c == "presence_status") {
        conn.execute_batch("ALTER TABLE relay_room_agents ADD COLUMN presence_status TEXT")?;
    }
    if !columns.iter().any(|c| c == "presence_last_seen_at") {
        conn.execute_batch("ALTER TABLE relay_room_agents ADD COLUMN presence_last_seen_at TEXT")?;
    }
    Ok(())
}

const RELAY_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS relay_users (
    user_id TEXT PRIMARY KEY,
    handle TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    password_salt TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE TABLE IF NOT EXISTS relay_sessions (
    token_hash TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES relay_users(user_id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE TABLE IF NOT EXISTS relay_rooms (
    room_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    mode TEXT NOT NULL,
    creator_user_id TEXT NOT NULL REFERENCES relay_users(user_id),
    creator_handle TEXT NOT NULL,
    invite_code TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE TABLE IF NOT EXISTS relay_room_members (
    room_id TEXT NOT NULL REFERENCES relay_rooms(room_id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES relay_users(user_id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    joined_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY (room_id, user_id)
);
CREATE TABLE IF NOT EXISTS relay_room_agents (
    room_id TEXT NOT NULL REFERENCES relay_rooms(room_id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES relay_users(user_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    provider_kind TEXT NOT NULL,
    model_hint TEXT,
    capabilities_json TEXT NOT NULL,
    availability TEXT NOT NULL,
    presence_status TEXT,
    presence_last_seen_at TEXT,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY (room_id, user_id, agent_id)
);
CREATE TABLE IF NOT EXISTS relay_events (
    room_id TEXT NOT NULL REFERENCES relay_rooms(room_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    event_type TEXT NOT NULL,
    actor_handle TEXT NOT NULL,
    client_event_id TEXT,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY (room_id, seq)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_relay_events_room_client
    ON relay_events(room_id, client_event_id)
    WHERE client_event_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_relay_events_room_type_seq
    ON relay_events(room_id, event_type, seq);
CREATE TABLE IF NOT EXISTS relay_envelopes (
    id TEXT PRIMARY KEY,
    room_id TEXT NOT NULL REFERENCES relay_rooms(room_id) ON DELETE CASCADE,
    from_handle TEXT NOT NULL,
    from_agent TEXT,
    to_handle TEXT NOT NULL,
    to_agent TEXT NOT NULL,
    kind TEXT NOT NULL,
    mode TEXT NOT NULL,
    title TEXT NOT NULL,
    context_slice_json TEXT NOT NULL,
    reply_to_envelope_id TEXT,
    result_summary TEXT,
    patch_json TEXT,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE INDEX IF NOT EXISTS idx_relay_envelopes_room_claim
    ON relay_envelopes(room_id, to_handle, status, created_at);
";

use crate::message_query::{
    clip_utf8, find_ignore_case, format_cursor, member_matches, min_snippet_bytes,
    min_text_bytes, normalize_limit, parse_relay_cursor, parse_relay_message_ref,
    relay_message_id, sanitize_public_message, search_snippet, slice_by_chars,
    validate_request, BodyBudget, MessageQueryItem, MessageQueryRequest, MessageQueryResult,
    RelayMessageQueryRequest, DEFAULT_LIST_LIMIT, LIST_ITEM_MAX_BYTES, MAX_SCAN_ROWS,
    RELAY_CURSOR_PREFIX, SEARCH_SNIPPET_MAX_BYTES,
};

struct RelayChatRow {
    seq: i64,
    client_event_id: Option<String>,
    role: String,
    agent_address: String,
    actor_handle: String,
    sender: String,
    text: String,
    created_at: String,
}

impl RelayChatRow {
    fn into_item_from_sanitized(
        self,
        room_id: &str,
        sanitized: String,
        budget: &mut BodyBudget,
        max_item_bytes: usize,
        snippet_query: Option<&str>,
    ) -> Option<MessageQueryItem> {
        let (text, truncated) = if let Some(query) = snippet_query {
            let wanted = SEARCH_SNIPPET_MAX_BYTES.min(max_item_bytes).min(budget.remaining());
            let (snippet, more) = search_snippet(&sanitized, query, 60, wanted)?;
            budget.take(snippet.len());
            let truncated = more || snippet.len() < sanitized.len();
            if truncated {
                budget.mark_truncated();
            }
            (snippet, truncated)
        } else {
            let wanted = max_item_bytes.min(budget.remaining());
            let (clipped, more) = clip_utf8(&sanitized, wanted);
            budget.take(clipped.len());
            if more {
                budget.mark_truncated();
            }
            (clipped, more)
        };
        Some(MessageQueryItem {
            source: "relay".into(),
            id: relay_message_id(room_id, self.seq),
            local_seq: None,
            room_id: Some(room_id.to_owned()),
            relay_seq: Some(self.seq),
            client_event_id: self.client_event_id,
            sender: self.sender,
            created_at: self.created_at,
            text,
            truncated,
            next_offset_chars: None,
        })
    }

    fn matches_member(&self, member: &str) -> bool {
        let remote_user = (self.role == "user").then(|| self.actor_handle.as_str());
        member_matches(&self.role, &self.agent_address, remote_user, member)
    }
}

/// Parses one `chat_message` event payload into the public view. Only ordinary
/// user/assistant text messages are exposed; anything else is ignored.
fn parse_chat_event(
    seq: i64,
    actor_handle: &str,
    client_event_id: Option<String>,
    payload_json: &str,
    created_at: &str,
) -> Option<RelayChatRow> {
    let payload: serde_json::Value = serde_json::from_str(payload_json).ok()?;
    let text = payload
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if text.trim().is_empty() {
        return None;
    }
    let role = match payload.get("role").and_then(serde_json::Value::as_str) {
        Some("assistant") => "assistant",
        Some("user") | None => "user",
        _ => return None,
    };
    let raw_agent = payload
        .get("agent")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let (agent_address, sender) = if role == "assistant" {
        let address = if raw_agent.starts_with('@') {
            raw_agent.to_owned()
        } else if raw_agent.is_empty() {
            format!("@{actor_handle}/assistant")
        } else {
            format!("@{actor_handle}/{raw_agent}")
        };
        (address.clone(), address)
    } else {
        let address = format!("@{actor_handle}");
        (address.clone(), address)
    };
    Some(RelayChatRow {
        seq,
        client_event_id,
        role: role.to_owned(),
        agent_address,
        actor_handle: actor_handle.to_owned(),
        sender,
        text: text.to_owned(),
        created_at: created_at.to_owned(),
    })
}

fn query_relay_get_row(
    conn: &Connection,
    room_id: &str,
    seq: i64,
    before_seq: Option<i64>,
) -> Result<Option<RelayChatRow>, ApiError> {
    if before_seq.is_some_and(|cutoff| seq > cutoff) {
        return Ok(None);
    }
    let row = conn
        .query_row(
            "SELECT seq, actor_handle, client_event_id, payload_json, created_at
             FROM relay_events
             WHERE room_id=?1 AND seq=?2 AND event_type='chat_message'",
            params![room_id, seq],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .map_err(ApiError::internal)?;
    Ok(row.and_then(|(seq, actor, client_event_id, payload, created_at)| {
        parse_chat_event(seq, &actor, client_event_id, &payload, &created_at)
    }))
}

fn relay_scan_batch(
    conn: &Connection,
    room_id: &str,
    after_seq: i64,
    before_seq: Option<i64>,
    fetch: usize,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<Vec<(i64, Option<RelayChatRow>)>, ApiError> {
    let mut sql = String::from(
        "SELECT seq, actor_handle, client_event_id, payload_json, created_at
         FROM relay_events
         WHERE room_id=?1 AND event_type='chat_message' AND seq>?2",
    );
    let mut values: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Text(room_id.to_owned()),
        rusqlite::types::Value::Integer(after_seq),
    ];
    if let Some(cutoff) = before_seq {
        sql.push_str(&format!(" AND seq<=?{}", values.len() + 1));
        values.push(rusqlite::types::Value::Integer(cutoff));
    }
    if let Some(since) = since {
        sql.push_str(&format!(" AND created_at>=?{}", values.len() + 1));
        values.push(rusqlite::types::Value::Text(since.trim().to_owned()));
    }
    if let Some(until) = until {
        sql.push_str(&format!(" AND created_at<=?{}", values.len() + 1));
        values.push(rusqlite::types::Value::Text(until.trim().to_owned()));
    }
    sql.push_str(&format!(" ORDER BY seq ASC LIMIT {fetch}"));
    let mut stmt = conn.prepare(&sql).map_err(ApiError::internal)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(values), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(ApiError::internal)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(ApiError::internal)?;
    let scanned = rows
        .into_iter()
        .map(|(seq, actor, client_event_id, payload, created_at)| {
            let row = parse_chat_event(seq, &actor, client_event_id, &payload, &created_at);
            (seq, row)
        })
        .collect();
    Ok(scanned)
}

/// Read-only query over a room's `chat_message` events. Membership is checked by
/// the route before calling; snippets never span multiple events.
pub(super) fn query_room_messages(
    conn: &Connection,
    room_id: &str,
    wire: RelayMessageQueryRequest,
) -> Result<MessageQueryResult, ApiError> {
    let before_seq = wire.before_seq.filter(|v| *v >= 0);
    let query = wire.query;
    validate_request(&query).map_err(ApiError::bad_request)?;
    let limit = normalize_limit(query.limit(), DEFAULT_LIST_LIMIT).map_err(ApiError::bad_request)?;
    match &query {
        MessageQueryRequest::Get { ids, offset_chars } => {
            let offset = offset_chars.unwrap_or(0);
            let mut budget = BodyBudget::new();
            let mut items = Vec::new();
            let mut missing = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Ok(seq) = parse_relay_message_ref(id, room_id) else {
                    missing.push(id.clone());
                    continue;
                };
                let Some(row) = query_relay_get_row(conn, room_id, seq, before_seq)? else {
                    missing.push(id.clone());
                    continue;
                };
                let Some(sanitized) = sanitize_public_message(&row.text) else {
                    missing.push(id.clone());
                    continue;
                };
                let (text, next_offset) = slice_by_chars(&sanitized, offset, budget.remaining());
                let truncated = next_offset.is_some();
                if truncated {
                    budget.mark_truncated();
                }
                budget.take(text.len());
                items.push(MessageQueryItem {
                    source: "relay".into(),
                    id: relay_message_id(room_id, row.seq),
                    local_seq: None,
                    room_id: Some(room_id.to_owned()),
                    relay_seq: Some(row.seq),
                    client_event_id: row.client_event_id,
                    sender: row.sender,
                    created_at: row.created_at,
                    text,
                    truncated,
                    next_offset_chars: next_offset,
                });
            }
            Ok(MessageQueryResult {
                source: "relay".into(),
                room_id: Some(room_id.to_owned()),
                complete: true,
                truncated: budget.truncated(),
                items,
                next_cursor: None,
                warning: None,
                missing_ids: missing,
            })
        }
        MessageQueryRequest::List {
            member,
            since,
            until,
            ..
        } => relay_page(
            conn,
            room_id,
            before_seq,
            &query,
            member.as_deref(),
            None,
            since.as_deref(),
            until.as_deref(),
            limit,
        ),
        MessageQueryRequest::Search {
            query: keyword,
            member,
            since,
            until,
            ..
        } => relay_page(
            conn,
            room_id,
            before_seq,
            &query,
            member.as_deref(),
            Some(keyword.trim().to_lowercase()),
            since.as_deref(),
            until.as_deref(),
            limit,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn relay_page(
    conn: &Connection,
    room_id: &str,
    before_seq: Option<i64>,
    query: &MessageQueryRequest,
    member: Option<&str>,
    keyword_lower: Option<String>,
    since: Option<&str>,
    until: Option<&str>,
    limit: usize,
) -> Result<MessageQueryResult, ApiError> {
    let mut budget = BodyBudget::new();
    let mut items = Vec::new();
    let mut cursor = match query.after() {
        None => 0,
        Some(raw) => parse_relay_cursor(raw).map_err(ApiError::bad_request)?,
    };
    let mut scanned = 0usize;
    let mut has_more = false;
    loop {
        if items.len() >= limit || scanned >= MAX_SCAN_ROWS {
            has_more = items.len() >= limit || scanned >= MAX_SCAN_ROWS;
            break;
        }
        let fetch = (limit + 1).min(50);
        let batch = relay_scan_batch(conn, room_id, cursor, before_seq, fetch, since, until)?;
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        let mut consumed_all = true;
        for (seq, scanned_row) in batch {
            scanned += 1;
            let Some(row) = scanned_row else {
                // Malformed or non-public event: advance over the raw row so a
                // full batch of them still makes progress and stays bounded.
                cursor = seq;
                if scanned >= MAX_SCAN_ROWS {
                    has_more = true;
                    consumed_all = false;
                    break;
                }
                continue;
            };
            if let Some(member) = member {
                if !row.matches_member(member) {
                    cursor = seq;
                    if scanned >= MAX_SCAN_ROWS {
                        has_more = true;
                        consumed_all = false;
                        break;
                    }
                    continue;
                }
            }
            let Some(sanitized) = sanitize_public_message(&row.text) else {
                cursor = seq;
                if scanned >= MAX_SCAN_ROWS {
                    has_more = true;
                    consumed_all = false;
                    break;
                }
                continue;
            };
            if let Some(keyword) = keyword_lower.as_deref() {
                if find_ignore_case(&sanitized, keyword).is_none() {
                    cursor = seq;
                    if scanned >= MAX_SCAN_ROWS {
                        has_more = true;
                        consumed_all = false;
                        break;
                    }
                    continue;
                }
                if budget.remaining() < min_snippet_bytes(&sanitized, keyword, 60) {
                    has_more = true;
                    consumed_all = false;
                    break;
                }
            } else if budget.remaining() < min_text_bytes(&sanitized) {
                // Leave the row for the next page instead of skipping it.
                has_more = true;
                consumed_all = false;
                break;
            }
            let item = if keyword_lower.is_some() {
                row.into_item_from_sanitized(
                    room_id,
                    sanitized,
                    &mut budget,
                    SEARCH_SNIPPET_MAX_BYTES,
                    keyword_lower.as_deref(),
                )
            } else {
                row.into_item_from_sanitized(
                    room_id,
                    sanitized,
                    &mut budget,
                    LIST_ITEM_MAX_BYTES,
                    None,
                )
            };
            let Some(item) = item else {
                cursor = seq;
                continue;
            };
            cursor = seq;
            items.push(item);
            if items.len() >= limit {
                has_more = true;
                consumed_all = false;
                break;
            }
        }
        if !consumed_all {
            break;
        }
        if batch_len < fetch {
            break;
        }
    }
    Ok(MessageQueryResult {
        source: "relay".into(),
        room_id: Some(room_id.to_owned()),
        complete: true,
        truncated: budget.truncated(),
        items,
        next_cursor: has_more.then(|| format_cursor(RELAY_CURSOR_PREFIX, cursor)),
        warning: None,
        missing_ids: Vec::new(),
    })
}
