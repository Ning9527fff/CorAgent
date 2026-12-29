use super::http::RelayTransport;
use super::store::{load_group_status, require_active_account, SharedGroupStatus};
use crate::relay_protocol::{
    derive_idea_author, PublishEventRequest, RoomEvent, RoomIdeasResponse, ALLOWED_IDEA_STATUSES,
};
use crate::storage::Store;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Collaborative Idea board card scoped strictly to a single `group_id`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupIdea {
    pub id: String,
    pub group_id: String,
    pub title: String,
    pub summary: String,
    pub status: String,
    pub author_label: String,
    pub linked_outline_slug: Option<String>,
    pub updated_at: String,
}

/// Structured mutation parsed from a fenced ```` ```agentcrew-idea ```` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdeaBlockAction {
    pub action: String,
    pub id: Option<String>,
    pub title: Option<String>,
    pub summary: String,
    pub status: String,
    pub linked_outline_slug: Option<String>,
}

/// Extracts structured ```` ```agentcrew-idea ```` JSON blocks (single object, array, or NDJSON).
pub fn parse_idea_blocks(text: &str) -> Vec<IdeaBlockAction> {
    let mut blocks = Vec::new();
    let mut fence: Option<(u8, usize, bool)> = None;
    let mut buf = String::new();
    for raw in text.lines() {
        let t = raw.trim_start();
        match fence {
            None if !t.starts_with('>') => {
                if let Some(m @ (b'`' | b'~')) = t.as_bytes().first().copied() {
                    let w = t.bytes().take_while(|&b| b == m).count();
                    if w >= 3 && !(m == b'`' && t[w..].contains('`')) {
                        fence = Some((m, w, t[w..].trim().eq_ignore_ascii_case("agentcrew-idea")));
                        buf.clear();
                    }
                }
            }
            Some((om, ow, hit)) => {
                let w = t.bytes().take_while(|&b| b == om).count();
                if t.as_bytes().first().copied() == Some(om) && w >= ow && t[w..].trim().is_empty()
                {
                    fence = None;
                    if hit {
                        blocks.push(std::mem::take(&mut buf));
                    }
                } else if hit {
                    buf.push_str(raw);
                    buf.push('\n');
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for body in blocks.iter().map(|b| b.trim()).filter(|b| !b.is_empty()) {
        let mut vals = Vec::new();
        for item in serde_json::Deserializer::from_str(body).into_iter::<Value>() {
            match item {
                Ok(Value::Array(arr)) => vals.extend(arr),
                Ok(v @ Value::Object(_)) => vals.push(v),
                _ => break,
            }
        }
        if vals.is_empty() && !body.starts_with('[') {
            vals.extend(
                body.lines()
                    .filter_map(|l| serde_json::from_str(l.trim()).ok()),
            );
        }
        out.extend(vals.iter().filter_map(decode_idea_value));
    }
    out
}

fn opt_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn decode_idea_value(v: &Value) -> Option<IdeaBlockAction> {
    let act = v
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("upsert")
        .trim();
    let action = if act.is_empty()
        || matches!(
            act.to_ascii_lowercase().as_str(),
            "upsert" | "add" | "update"
        ) {
        "upsert".to_owned()
    } else if matches!(act.to_ascii_lowercase().as_str(), "delete" | "remove") {
        "delete".to_owned()
    } else {
        return None;
    };
    let (id, title) = (opt_str(v, "id"), opt_str(v, "title"));
    if (action == "upsert" && title.is_none())
        || (action == "delete" && id.is_none() && title.is_none())
    {
        return None;
    }
    let st = v.get("status").and_then(Value::as_str).unwrap_or("").trim();
    let status = if ALLOWED_IDEA_STATUSES.contains(&st) {
        st
    } else {
        "inbox"
    }
    .to_owned();
    let summary = v
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    Some(IdeaBlockAction {
        action,
        id,
        title,
        summary,
        status,
        linked_outline_slug: opt_str(v, "linked_outline_slug"),
    })
}

fn map_local_idea_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GroupIdea> {
    Ok(GroupIdea {
        id: r.get(0)?,
        group_id: r.get(1)?,
        title: r.get(2)?,
        summary: r.get(3)?,
        status: r.get(4)?,
        author_label: r.get(5)?,
        linked_outline_slug: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

fn map_mirror_idea_row(group_id: &str, r: &rusqlite::Row<'_>) -> rusqlite::Result<GroupIdea> {
    Ok(GroupIdea {
        id: r.get(0)?,
        group_id: group_id.to_owned(),
        title: r.get(1)?,
        summary: r.get(2)?,
        status: r.get(3)?,
        author_label: r.get(4)?,
        linked_outline_slug: r.get(5)?,
        updated_at: r.get(6)?,
    })
}

fn room_event_to_group_idea(group_id: &str, ev: &RoomEvent) -> Result<GroupIdea, String> {
    let id = opt_str(&ev.payload, "id")
        .ok_or_else(|| "Relay 返回的 Idea 事件缺少有效 id。".to_owned())?;
    let title = opt_str(&ev.payload, "title")
        .ok_or_else(|| "Relay 返回的 Idea 事件缺少有效标题。".to_owned())?;
    let summary = ev
        .payload
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let raw_status = ev
        .payload
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let status = if ALLOWED_IDEA_STATUSES.contains(&raw_status) {
        raw_status
    } else {
        "inbox"
    }
    .to_owned();
    let raw_author = ev.payload.get("author_label").and_then(Value::as_str);
    let author_label = derive_idea_author(&ev.actor_handle, raw_author);
    let linked_outline_slug = opt_str(&ev.payload, "linked_outline_slug");
    Ok(GroupIdea {
        id,
        group_id: group_id.to_owned(),
        title,
        summary,
        status,
        author_label,
        linked_outline_slug,
        updated_at: ev.created_at.clone(),
    })
}

fn binding_unchanged(store: &Store, gid: &str, binding: &SharedGroupStatus, my_handle: &str) -> bool {
    load_group_status(store, gid).ok().flatten().is_some_and(|now| {
        now.server_url == binding.server_url && now.room_id == binding.room_id
    }) && require_active_account(store, &binding.server_url)
        .is_ok_and(|(h, _)| h == my_handle)
}

pub(super) fn list_local_group_ideas(store: &Store, gid: &str) -> Result<Vec<GroupIdea>, String> {
    let conn = store.connect()?;
    let mut st = conn
        .prepare(
            "SELECT id, group_id, title, summary, status, author_label, linked_outline_slug, updated_at
             FROM group_ideas WHERE group_id = ?1 ORDER BY updated_at DESC, id ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([gid], map_local_idea_row)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

pub(super) fn list_mirror_ideas(
    store: &Store,
    gid: &str,
    server_url: &str,
    room_id: &str,
) -> Result<Vec<GroupIdea>, String> {
    let conn = store.connect()?;
    let mut st = conn
        .prepare(
            "SELECT id, title, summary, status, author_label, linked_outline_slug, updated_at
             FROM relay_room_ideas
             WHERE server_url = ?1 AND room_id = ?2 AND deleted = 0
             ORDER BY last_seq DESC, updated_at DESC, id ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map(params![server_url, room_id], |r| map_mirror_idea_row(gid, r))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

/// Lists ideas from the partitioned Relay mirror for bound groups, or local `group_ideas` for unbound groups.
#[allow(dead_code)]
pub(super) fn list_group_ideas(store: &Store, raw_gid: &str) -> Result<Vec<GroupIdea>, String> {
    let gid = store.parent_group_id(raw_gid.trim())?;
    if let Some(b) = load_group_status(store, &gid)? {
        return list_mirror_ideas(store, &gid, &b.server_url, &b.room_id);
    }
    list_local_group_ideas(store, &gid)
}

/// Lists ideas authoritatively: fetches the Relay snapshot for bound groups (replacing the
/// local mirror when `last_idea_seq` is not older), or reads local `group_ideas` when unbound.
pub(super) async fn list_group_ideas_with(
    store: &Store,
    transport: &RelayTransport,
    raw_gid: &str,
) -> Result<Vec<GroupIdea>, String> {
    let gid = store.parent_group_id(raw_gid.trim())?;
    let Some(binding) = load_group_status(store, &gid)? else {
        return list_local_group_ideas(store, &gid);
    };
    let (my_handle, token) = require_active_account(store, &binding.server_url)?;
    let snapshot = transport
        .get_room_ideas(&binding.server_url, &token, &binding.room_id)
        .await?;
    if !binding_unchanged(store, &gid, &binding, &my_handle) {
        return Err("共享房间或登录账号已切换，请刷新后重试。".into());
    }
    let _ = replace_room_ideas_snapshot(store, &binding.server_url, &binding.room_id, &snapshot)?;
    list_mirror_ideas(store, &gid, &binding.server_url, &binding.room_id)
}

pub(super) fn replace_room_ideas_snapshot(
    store: &Store,
    server_url: &str,
    room_id: &str,
    snapshot: &RoomIdeasResponse,
) -> Result<bool, String> {
    let mut conn = store.connect()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let current_seq: i64 = tx
        .query_row(
            "SELECT last_idea_seq FROM relay_room_idea_state
             WHERE server_url = ?1 AND room_id = ?2",
            params![server_url, room_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or(0);
    if snapshot.last_idea_seq < current_seq {
        return Ok(false);
    }
    // Remove rows and tombstones covered by this snapshot, but keep any newer
    // single-event confirmations (live updates or delete tombstones) intact.
    tx.execute(
        "DELETE FROM relay_room_ideas
         WHERE server_url = ?1 AND room_id = ?2 AND last_seq <= ?3",
        params![server_url, room_id, snapshot.last_idea_seq],
    )
    .map_err(|e| e.to_string())?;
    for idea in &snapshot.ideas {
        let status = if ALLOWED_IDEA_STATUSES.contains(&idea.status.as_str()) {
            idea.status.as_str()
        } else {
            "inbox"
        };
        tx.execute(
            "INSERT INTO relay_room_ideas(
                server_url, room_id, id, title, summary, status,
                author_label, linked_outline_slug, last_seq, updated_at, deleted
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)
             ON CONFLICT(server_url, room_id, id) DO NOTHING",
            params![
                server_url,
                room_id,
                idea.id,
                idea.title,
                idea.summary,
                status,
                idea.author_label,
                idea.linked_outline_slug,
                snapshot.last_idea_seq,
                idea.updated_at,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.execute(
        "INSERT INTO relay_room_idea_state(server_url, room_id, last_idea_seq, updated_at)
         VALUES(?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         ON CONFLICT(server_url, room_id) DO UPDATE SET
             last_idea_seq = MAX(relay_room_idea_state.last_idea_seq, excluded.last_idea_seq),
             updated_at = excluded.updated_at",
        params![server_url, room_id, snapshot.last_idea_seq],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(true)
}

fn upsert_or_tombstone_idea_in_tx(
    tx: &Transaction<'_>,
    server_url: &str,
    room_id: &str,
    ev: &RoomEvent,
) -> Result<(), String> {
    match ev.event_type.as_str() {
        "idea_upsert" => {
            let Some(id) = opt_str(&ev.payload, "id") else {
                return Ok(());
            };
            let Some(title) = opt_str(&ev.payload, "title") else {
                return Ok(());
            };
            let summary = ev
                .payload
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw_status = ev
                .payload
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let status = if ALLOWED_IDEA_STATUSES.contains(&raw_status) {
                raw_status
            } else {
                "inbox"
            };
            let raw_author = ev.payload.get("author_label").and_then(Value::as_str);
            let author_label = derive_idea_author(&ev.actor_handle, raw_author);
            let outline = opt_str(&ev.payload, "linked_outline_slug");
            tx.execute(
                "INSERT INTO relay_room_ideas(
                    server_url, room_id, id, title, summary, status,
                    author_label, linked_outline_slug, last_seq, updated_at, deleted
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)
                 ON CONFLICT(server_url, room_id, id) DO UPDATE SET
                     title = excluded.title,
                     summary = excluded.summary,
                     status = excluded.status,
                     author_label = excluded.author_label,
                     linked_outline_slug = excluded.linked_outline_slug,
                     last_seq = excluded.last_seq,
                     updated_at = excluded.updated_at,
                     deleted = 0
                 WHERE relay_room_ideas.last_seq < excluded.last_seq",
                params![
                    server_url,
                    room_id,
                    id,
                    title,
                    summary,
                    status,
                    author_label,
                    outline,
                    ev.seq,
                    ev.created_at,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        "idea_delete" => {
            if let Some(id) = opt_str(&ev.payload, "id") {
                tx.execute(
                    "INSERT INTO relay_room_ideas(
                        server_url, room_id, id, title, summary, status,
                        author_label, linked_outline_slug, last_seq, updated_at, deleted
                     ) VALUES(?1, ?2, ?3, '', '', 'inbox', '', NULL, ?4, ?5, 1)
                     ON CONFLICT(server_url, room_id, id) DO UPDATE SET
                         last_seq = excluded.last_seq,
                         updated_at = excluded.updated_at,
                         deleted = 1
                     WHERE relay_room_ideas.last_seq < excluded.last_seq",
                    params![server_url, room_id, id, ev.seq, ev.created_at],
                )
                .map_err(|e| e.to_string())?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn room_idea_state_seq(
    tx: &Transaction<'_>,
    server_url: &str,
    room_id: &str,
) -> Result<i64, String> {
    Ok(tx
        .query_row(
            "SELECT last_idea_seq FROM relay_room_idea_state
             WHERE server_url = ?1 AND room_id = ?2",
            params![server_url, room_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or(0))
}

/// Applies a single confirmed `POST /events` response to the partitioned mirror WITHOUT
/// advancing room-wide `last_idea_seq`, so earlier unpulled peer events are never skipped.
/// Events already covered by the room's `last_idea_seq` are ignored to avoid resurrecting
/// deleted cards or rolling back state from late deduplicated responses.
pub(super) fn apply_confirmed_idea_event_in_tx(
    tx: &Transaction<'_>,
    server_url: &str,
    room_id: &str,
    ev: &RoomEvent,
) -> Result<(), String> {
    if !matches!(ev.event_type.as_str(), "idea_upsert" | "idea_delete") {
        return Ok(());
    }
    if ev.seq <= room_idea_state_seq(tx, server_url, room_id)? {
        return Ok(());
    }
    upsert_or_tombstone_idea_in_tx(tx, server_url, room_id, ev)
}

/// Applies one contiguous Relay `idea_upsert` or `idea_delete` event from `list_room_events`
/// to the partitioned room mirror, advancing room-wide `last_idea_seq`.
/// Ignores events at or below the stored `last_idea_seq` to prevent rollback or resurrection.
pub(super) fn apply_idea_event_to_mirror_in_tx(
    tx: &Transaction<'_>,
    server_url: &str,
    room_id: &str,
    ev: &RoomEvent,
) -> Result<bool, String> {
    if !matches!(ev.event_type.as_str(), "idea_upsert" | "idea_delete") {
        return Ok(false);
    }
    if ev.seq <= room_idea_state_seq(tx, server_url, room_id)? {
        return Ok(false);
    }
    upsert_or_tombstone_idea_in_tx(tx, server_url, room_id, ev)?;
    advance_idea_state_seq(tx, server_url, room_id, ev.seq)
}

fn advance_idea_state_seq(
    tx: &Transaction<'_>,
    server_url: &str,
    room_id: &str,
    seq: i64,
) -> Result<bool, String> {
    tx.execute(
        "INSERT INTO relay_room_idea_state(server_url, room_id, last_idea_seq, updated_at)
         VALUES(?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         ON CONFLICT(server_url, room_id) DO UPDATE SET
             last_idea_seq = MAX(relay_room_idea_state.last_idea_seq, excluded.last_idea_seq),
             updated_at = excluded.updated_at",
        params![server_url, room_id, seq],
    )
    .map_err(|e| e.to_string())?;
    Ok(true)
}

pub(super) fn is_idea_publish_logged(
    store: &Store,
    server_url: &str,
    room_id: &str,
    client_event_id: &str,
) -> Result<bool, String> {
    let conn = store.connect()?;
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM relay_idea_publish_log
             WHERE server_url = ?1 AND room_id = ?2 AND client_event_id = ?3",
            params![server_url, room_id, client_event_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(found.is_some())
}

pub(super) fn record_idea_publish_log_in_tx(
    tx: &Transaction<'_>,
    server_url: &str,
    room_id: &str,
    client_event_id: &str,
    event_seq: i64,
) -> Result<(), String> {
    tx.execute(
        "INSERT OR IGNORE INTO relay_idea_publish_log(server_url, room_id, client_event_id, event_seq)
         VALUES(?1, ?2, ?3, ?4)",
        params![server_url, room_id, client_event_id, event_seq],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) fn find_mirror_idea_by_title(
    store: &Store,
    server_url: &str,
    room_id: &str,
    title: &str,
) -> Result<Option<(String, Option<String>)>, String> {
    store
        .connect()?
        .query_row(
            "SELECT id, linked_outline_slug FROM relay_room_ideas
             WHERE server_url = ?1 AND room_id = ?2 AND title = ?3 AND deleted = 0
             ORDER BY last_seq DESC LIMIT 1",
            params![server_url, room_id, title],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())
}

pub(super) fn find_mirror_idea_outline(
    store: &Store,
    server_url: &str,
    room_id: &str,
    id: &str,
) -> Result<Option<String>, String> {
    store
        .connect()?
        .query_row(
            "SELECT linked_outline_slug FROM relay_room_ideas
             WHERE server_url = ?1 AND room_id = ?2 AND id = ?3 AND deleted = 0",
            params![server_url, room_id, id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())
        .map(Option::flatten)
}

pub(super) fn stable_idea_id_for_event(room_id: &str, client_event_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(room_id.as_bytes());
    hasher.update(b":");
    hasher.update(client_event_id.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(24);
    for b in &digest[..12] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("idea-{hex}")
}

fn pending_manual_event_keys(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static KEYS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    KEYS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn manual_op_fingerprint(server_url: &str, room_id: &str, event_type: &str, payload: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server_url.as_bytes());
    hasher.update(b"\0");
    hasher.update(room_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(event_type.as_bytes());
    hasher.update(b"\0");
    hasher.update(serde_json::to_string(payload).unwrap_or_default().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn get_or_create_manual_event_key(fingerprint: &str) -> Result<String, String> {
    let mut map = pending_manual_event_keys()
        .lock()
        .map_err(|e| e.to_string())?;
    if let Some(existing) = map.get(fingerprint) {
        return Ok(existing.clone());
    }
    let key = format!("manual-idea:{}", uuid::Uuid::new_v4());
    map.insert(fingerprint.to_owned(), key.clone());
    Ok(key)
}

fn clear_manual_event_key(fingerprint: &str) {
    if let Ok(mut map) = pending_manual_event_keys().lock() {
        map.remove(fingerprint);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn idea_upsert_with(
    store: &Store,
    transport: &RelayTransport,
    raw_gid: &str,
    id: Option<&str>,
    title: &str,
    summary: &str,
    status: &str,
    linked_outline_slug: Option<&str>,
) -> Result<GroupIdea, String> {
    let gid = store.parent_group_id(raw_gid.trim())?;
    let (title, status) = (title.trim(), status.trim());
    if title.is_empty() {
        return Err("Idea 标题不能为空。".into());
    }
    if !ALLOWED_IDEA_STATUSES.contains(&status) {
        return Err("Idea 状态仅支持 inbox、discussing、scheduled 或 archived。".into());
    }
    let idea_id = id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("idea-{}", uuid::Uuid::new_v4()));
    let outline = linked_outline_slug.map(str::trim).filter(|s| !s.is_empty());

    if let Some(binding) = load_group_status(store, &gid)? {
        let (my_handle, token) = require_active_account(store, &binding.server_url)?;
        // Verify the Relay server supports the snapshot endpoint before writing so old
        // servers never accept a mutation only to fail on the follow-up read.
        let snapshot = transport
            .get_room_ideas(&binding.server_url, &token, &binding.room_id)
            .await?;
        if !binding_unchanged(store, &gid, &binding, &my_handle) {
            return Err("共享房间或登录账号已切换，请刷新后重试。".into());
        }
        let _ = replace_room_ideas_snapshot(store, &binding.server_url, &binding.room_id, &snapshot)?;

        let author = format!("@{my_handle}");
        let payload = json!({
            "id": idea_id,
            "title": title,
            "summary": summary.trim(),
            "status": status,
            "author_label": author,
            "linked_outline_slug": outline,
        });
        let fp = manual_op_fingerprint(&binding.server_url, &binding.room_id, "idea_upsert", &payload);
        let client_event_id = get_or_create_manual_event_key(&fp)?;
        let req = PublishEventRequest {
            event_type: "idea_upsert".into(),
            client_event_id: Some(client_event_id),
            payload,
        };
        let ev = transport
            .publish_room_event(&binding.server_url, &token, &binding.room_id, &req)
            .await?;
        clear_manual_event_key(&fp);
        let confirmed = room_event_to_group_idea(&gid, &ev)?;
        if binding_unchanged(store, &gid, &binding, &my_handle) {
            let mut conn = store.connect()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            apply_confirmed_idea_event_in_tx(&tx, &binding.server_url, &binding.room_id, &ev)?;
            tx.commit().map_err(|e| e.to_string())?;
            crate::events::emit_conversation_sync(&gid);
        }
        return Ok(confirmed);
    }

    let idea = {
        let conn = store.connect()?;
        if let Some(owner) = conn
            .query_row(
                "SELECT group_id FROM group_ideas WHERE id = ?1",
                [&idea_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
        {
            if owner != gid {
                return Err("目标 Idea 不属于当前协作群聊。".into());
            }
        }
        conn.execute(
            "INSERT INTO group_ideas(id, group_id, title, summary, status, author_label, linked_outline_slug)
             VALUES(?1, ?2, ?3, ?4, ?5, 'local', ?6)
             ON CONFLICT(id) DO UPDATE SET
                 title = excluded.title, summary = excluded.summary, status = excluded.status,
                 author_label = excluded.author_label, linked_outline_slug = excluded.linked_outline_slug,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE group_ideas.group_id = excluded.group_id",
            params![idea_id, gid, title, summary.trim(), status, outline],
        )
        .map_err(|e| e.to_string())?;
        conn.query_row(
            "SELECT id, group_id, title, summary, status, author_label, linked_outline_slug, updated_at
             FROM group_ideas WHERE id = ?1 AND group_id = ?2",
            params![idea_id, gid],
            map_local_idea_row,
        )
        .map_err(|e| e.to_string())?
    };
    crate::events::emit_conversation_sync(&gid);
    Ok(idea)
}

pub(super) async fn idea_delete_with(
    store: &Store,
    transport: &RelayTransport,
    raw_gid: &str,
    id: &str,
) -> Result<(), String> {
    let gid = store.parent_group_id(raw_gid.trim())?;
    let id = id.trim();
    if id.is_empty() {
        return Err("Idea 标识不能为空。".into());
    }
    if let Some(binding) = load_group_status(store, &gid)? {
        let (my_handle, token) = require_active_account(store, &binding.server_url)?;
        let snapshot = transport
            .get_room_ideas(&binding.server_url, &token, &binding.room_id)
            .await?;
        if !binding_unchanged(store, &gid, &binding, &my_handle) {
            return Err("共享房间或登录账号已切换，请刷新后重试。".into());
        }
        let _ = replace_room_ideas_snapshot(store, &binding.server_url, &binding.room_id, &snapshot)?;

        let payload = json!({ "id": id });
        let fp = manual_op_fingerprint(&binding.server_url, &binding.room_id, "idea_delete", &payload);
        let client_event_id = get_or_create_manual_event_key(&fp)?;
        let req = PublishEventRequest {
            event_type: "idea_delete".into(),
            client_event_id: Some(client_event_id),
            payload,
        };
        let ev = transport
            .publish_room_event(&binding.server_url, &token, &binding.room_id, &req)
            .await?;
        clear_manual_event_key(&fp);
        if binding_unchanged(store, &gid, &binding, &my_handle) {
            let mut conn = store.connect()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            apply_confirmed_idea_event_in_tx(&tx, &binding.server_url, &binding.room_id, &ev)?;
            tx.commit().map_err(|e| e.to_string())?;
            crate::events::emit_conversation_sync(&gid);
        }
        return Ok(());
    }
    store
        .connect()?
        .execute(
            "DELETE FROM group_ideas WHERE id = ?1 AND group_id = ?2",
            params![id, gid],
        )
        .map_err(|e| e.to_string())?;
    crate::events::emit_conversation_sync(&gid);
    Ok(())
}
