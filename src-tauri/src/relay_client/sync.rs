use super::http::RelayTransport;
use super::ideas::{
    apply_confirmed_idea_event_in_tx, apply_idea_event_to_mirror_in_tx, find_mirror_idea_by_title,
    find_mirror_idea_outline, is_idea_publish_logged, parse_idea_blocks,
    record_idea_publish_log_in_tx, replace_room_ideas_snapshot, stable_idea_id_for_event,
};
use super::store::{
    collect_outbound_messages, load_group_status, require_active_account, upsert_shared_doc_in_tx,
    SharedGroupStatus,
};
use crate::relay_protocol::{PublishEventRequest, RoomEvent};
use crate::storage::Store;
use rusqlite::{params, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

type ReceiptKey = (String, String, i64);
const MAX_PUBLISH_RECEIPTS: usize = 512;

/// In-memory publish receipts mapping `(server_url, room_id, relay_seq)` back to
/// the local message `item_id` (`client_event_id`). Used to correlate Relay
/// query results when the server response omits `client_event_id`.
fn publish_receipts() -> &'static Mutex<HashMap<ReceiptKey, String>> {
    static RECEIPTS: OnceLock<Mutex<HashMap<ReceiptKey, String>>> = OnceLock::new();
    RECEIPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn record_publish_receipt(
    server_url: &str,
    room_id: &str,
    event_seq: i64,
    item_id: &str,
) {
    if event_seq <= 0 || item_id.trim().is_empty() {
        return;
    }
    if let Ok(mut map) = publish_receipts().lock() {
        if map.len() >= MAX_PUBLISH_RECEIPTS && !map.contains_key(&(
            server_url.to_owned(),
            room_id.to_owned(),
            event_seq,
        )) {
            map.clear();
        }
        map.insert(
            (server_url.to_owned(), room_id.to_owned(), event_seq),
            item_id.to_owned(),
        );
    }
}

pub(crate) fn published_item_for_relay_seq(
    server_url: &str,
    room_id: &str,
    event_seq: i64,
) -> Option<String> {
    publish_receipts().lock().ok().and_then(|map| {
        map.get(&(server_url.to_owned(), room_id.to_owned(), event_seq))
            .cloned()
    })
}

type CursorKey = (PathBuf, String, String);

/// Summary returned after one bidirectional room synchronization pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelaySyncSummary {
    pub group_id: String,
    pub room_id: String,
    pub published_messages: usize,
    pub pulled_events: usize,
    pub last_event_seq: i64,
}

fn published_cursors() -> &'static Mutex<HashMap<CursorKey, i64>> {
    static CURSORS: OnceLock<Mutex<HashMap<CursorKey, i64>>> = OnceLock::new();
    CURSORS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn binding_matches(store: &Store, group_id: &str, binding: &SharedGroupStatus, my_handle: &str) -> bool {
    load_group_status(store, group_id)
        .ok()
        .flatten()
        .is_some_and(|now| now.server_url == binding.server_url && now.room_id == binding.room_id)
        && require_active_account(store, &binding.server_url)
            .is_ok_and(|(h, _)| h == my_handle)
}

/// Publishes new local group messages to the bound Relay room and ingests
/// remote incremental events idempotently into SQLite.
pub(super) async fn sync_group_once(
    store: &Store,
    transport: &RelayTransport,
    raw_group_id: &str,
) -> Result<RelaySyncSummary, String> {
    let group_id = store.parent_group_id(raw_group_id.trim())?;
    let binding = load_group_status(store, &group_id)?
        .ok_or_else(|| "该群聊尚未绑定共享协作房间。".to_owned())?;
    let (my_handle, token) = require_active_account(store, &binding.server_url)?;

    let cursor_key = (
        store.path.clone(),
        group_id.clone(),
        binding.room_id.clone(),
    );
    let after_local_seq = {
        let map = published_cursors().lock().map_err(|e| e.to_string())?;
        map.get(&cursor_key).copied().unwrap_or(0)
    };

    let (pending_outbound, session_active) =
        collect_outbound_messages(store, &group_id, after_local_seq)?;
    let mut published = 0usize;
    let mut advanced_local_seq = after_local_seq;
    for (seq, item_id, role, agent, text) in pending_outbound {
        if session_active && role == "assistant" {
            break;
        }
        let receipt = transport
            .publish_room_event(
                &binding.server_url,
                &token,
                &binding.room_id,
                &PublishEventRequest {
                    event_type: "chat_message".into(),
                    client_event_id: Some(item_id.clone()),
                    payload: json!({ "role": role, "agent": agent, "text": text }),
                },
            )
            .await?;
        record_publish_receipt(&binding.server_url, &binding.room_id, receipt.seq, &item_id);
        if role == "assistant" {
            publish_assistant_idea_blocks(
                store, transport, &group_id, &binding, &my_handle, &token, &item_id, &agent, &text,
            )
            .await?;
        }
        advanced_local_seq = seq;
        published += 1;
    }
    if advanced_local_seq > after_local_seq {
        let mut map = published_cursors().lock().map_err(|e| e.to_string())?;
        map.insert(cursor_key, advanced_local_seq);
    }

    let events = transport
        .list_room_events(
            &binding.server_url,
            &token,
            &binding.room_id,
            binding.last_event_seq,
            200,
        )
        .await?;
    if !binding_matches(store, &group_id, &binding, &my_handle) {
        return Ok(RelaySyncSummary {
            group_id,
            room_id: binding.room_id,
            published_messages: published,
            pulled_events: 0,
            last_event_seq: binding.last_event_seq,
        });
    }
    let next_seq = apply_room_events(
        store,
        &group_id,
        &binding.server_url,
        &binding.room_id,
        &my_handle,
        binding.last_event_seq,
        &events,
    )?;
    if !events.is_empty() {
        crate::events::emit_conversation_sync(&group_id);
    }

    Ok(RelaySyncSummary {
        group_id,
        room_id: binding.room_id,
        published_messages: published,
        pulled_events: events.len(),
        last_event_seq: next_seq,
    })
}

#[allow(clippy::too_many_arguments)]
async fn publish_assistant_idea_blocks(
    store: &Store,
    transport: &RelayTransport,
    group_id: &str,
    binding: &SharedGroupStatus,
    my_handle: &str,
    token: &str,
    item_id: &str,
    agent: &str,
    text: &str,
) -> Result<(), String> {
    let actions = parse_idea_blocks(text);
    if actions.is_empty() {
        return Ok(());
    }
    let mut pending = Vec::new();
    for (idx, act) in actions.into_iter().enumerate() {
        let client_event_id = format!("idea:{item_id}:{idx}");
        if !is_idea_publish_logged(store, &binding.server_url, &binding.room_id, &client_event_id)? {
            pending.push((client_event_id, act));
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    // Pull the authoritative snapshot before resolving target ids/outlines by title so
    // stale mirrors cannot cause duplicate creates or skip deletes, and old servers fail
    // before any write is sent.
    let snapshot = transport
        .get_room_ideas(&binding.server_url, token, &binding.room_id)
        .await?;
    if !binding_matches(store, group_id, binding, my_handle) {
        return Err("共享房间或登录账号已切换，已中止写入看板镜像。".into());
    }
    let _ = replace_room_ideas_snapshot(store, &binding.server_url, &binding.room_id, &snapshot)?;

    let author = format!("@{my_handle}/{agent}");
    for (client_event_id, act) in pending {
        let req = if act.action == "delete" {
            let target_id = match act.id {
                Some(id) => Some(id),
                None => match act.title {
                    Some(ref title) => find_mirror_idea_by_title(
                        store,
                        &binding.server_url,
                        &binding.room_id,
                        title,
                    )?
                    .map(|(id, _)| id),
                    None => None,
                },
            };
            let Some(id) = target_id else {
                let mut conn = store.connect()?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| e.to_string())?;
                record_idea_publish_log_in_tx(
                    &tx,
                    &binding.server_url,
                    &binding.room_id,
                    &client_event_id,
                    0,
                )?;
                tx.commit().map_err(|e| e.to_string())?;
                continue;
            };
            PublishEventRequest {
                event_type: "idea_delete".into(),
                client_event_id: Some(client_event_id.clone()),
                payload: json!({ "id": id }),
            }
        } else {
            let Some(title) = act.title else {
                continue;
            };
            let (id, existing_outline) = match act.id {
                Some(explicit) => {
                    let outline = find_mirror_idea_outline(
                        store,
                        &binding.server_url,
                        &binding.room_id,
                        &explicit,
                    )?;
                    (explicit, outline)
                }
                None => match find_mirror_idea_by_title(
                    store,
                    &binding.server_url,
                    &binding.room_id,
                    &title,
                )? {
                    Some((id, outline)) => (id, outline),
                    None => (
                        stable_idea_id_for_event(&binding.room_id, &client_event_id),
                        None,
                    ),
                },
            };
            let linked_outline_slug = act.linked_outline_slug.or(existing_outline);
            PublishEventRequest {
                event_type: "idea_upsert".into(),
                client_event_id: Some(client_event_id.clone()),
                payload: json!({
                    "id": id,
                    "title": title,
                    "summary": act.summary,
                    "status": act.status,
                    "author_label": author,
                    "linked_outline_slug": linked_outline_slug,
                }),
            }
        };

        let ev = transport
            .publish_room_event(&binding.server_url, token, &binding.room_id, &req)
            .await?;
        if !binding_matches(store, group_id, binding, my_handle) {
            return Err("共享房间或登录账号已切换，已中止写入看板镜像。".into());
        }
        let mut conn = store.connect()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        record_idea_publish_log_in_tx(
            &tx,
            &binding.server_url,
            &binding.room_id,
            &client_event_id,
            ev.seq,
        )?;
        apply_confirmed_idea_event_in_tx(&tx, &binding.server_url, &binding.room_id, &ev)?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn apply_room_events(
    store: &Store,
    group_id: &str,
    server_url: &str,
    room_id: &str,
    my_handle: &str,
    prev_seq: i64,
    events: &[RoomEvent],
) -> Result<i64, String> {
    if events.is_empty() {
        return Ok(prev_seq);
    }
    let mut conn = store.connect()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let mut max_seq = prev_seq;
    for ev in events {
        apply_single_event(&tx, group_id, server_url, room_id, my_handle, ev)?;
        if ev.seq > max_seq {
            max_seq = ev.seq;
        }
    }
    tx.execute(
        "UPDATE relay_shared_groups
         SET last_event_seq = MAX(last_event_seq, ?1),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE group_id = ?2",
        params![max_seq, group_id],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(max_seq)
}

fn apply_single_event(
    tx: &Transaction<'_>,
    group_id: &str,
    server_url: &str,
    room_id: &str,
    my_handle: &str,
    ev: &RoomEvent,
) -> Result<(), String> {
    match ev.event_type.as_str() {
        "chat_message" if ev.actor_handle != my_handle => {
            let text = str_field(&ev.payload, "text");
            if text.is_empty() {
                return Ok(());
            }
            let raw_role = str_field(&ev.payload, "role");
            let role = if raw_role == "assistant" {
                "assistant"
            } else {
                "user"
            };
            let raw_agent = str_field(&ev.payload, "agent");
            let (agent_col, body) = if role == "assistant" {
                let addr = if raw_agent.starts_with('@') {
                    raw_agent.to_owned()
                } else if raw_agent.is_empty() {
                    format!("@{}/assistant", ev.actor_handle)
                } else {
                    format!("@{}/{raw_agent}", ev.actor_handle)
                };
                (addr, text.to_owned())
            } else {
                (
                    format!("@{}", ev.actor_handle),
                    format!("[@{}] {text}", ev.actor_handle),
                )
            };
            let item_id = format!("remote:{room_id}:{}", ev.seq);
            tx.execute(
                "INSERT OR IGNORE INTO codex_messages(conversation_id, item_id, role, text, agent)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![group_id, item_id, role, body, agent_col],
            )
            .map_err(|e| e.to_string())?;
        }
        "shared_doc_upsert" => {
            upsert_shared_doc_in_tx(tx, group_id, &ev.actor_handle, &ev.payload)?;
        }
        "idea_upsert" | "idea_delete" => {
            apply_idea_event_to_mirror_in_tx(tx, server_url, room_id, ev)?;
        }
        _ => {}
    }
    Ok(())
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}
