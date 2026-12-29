mod commands;
mod dispatch;
mod evolution;
mod governance;
mod http;
mod ideas;
mod patches;
mod store;
mod sync;

pub use commands::*;
pub use dispatch::{capture_tributary_patch, capture_workspace_tree, RemoteDispatchInput};
pub use evolution::{build_evolution_snapshot, SubagentEvolutionNode, SubagentEvolutionSnapshot};
pub(crate) use governance::{build_group_shared_context_filtered, SharedContextFilter};
pub use governance::GroupSharedDoc;
pub use ideas::{parse_idea_blocks, GroupIdea, IdeaBlockAction};
pub use patches::{
    apply_patch_stream, check_patch_stream, list_patch_streams, reject_patch_stream,
    validate_patch_safety, RelayPatchStream,
};
pub use store::{normalize_server_url, RelayAccountView, SharedGroupStatus};
pub use sync::RelaySyncSummary;
pub(crate) use sync::published_item_for_relay_seq;
#[cfg(test)]
pub(crate) use sync::record_publish_receipt;

use crate::collaboration::remote;
use commands::envelope_list_with;
use dispatch::{claim_and_validate_envelopes_with, complete_claimed_envelope_with};
use http::RelayTransport;
pub(crate) use http::RelayQueryError;
use crate::message_query::{MessageQueryRequest, MessageQueryResult, RelayMessageQueryRequest};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use store::{
    append_group_assistant_reply, ensure_relay_worker_session, is_globally_paused,
    list_active_shared_groups, read_relay_worker_reply, recover_local_claims,
    resolve_local_worker_model, upsert_inbound_subagent_run,
};
use sync::sync_group_once;
use tauri::Manager;

static TICK_ACTIVE: AtomicBool = AtomicBool::new(false);

struct TickResetGuard;

impl Drop for TickResetGuard {
    fn drop(&mut self) {
        TICK_ACTIVE.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
struct InFlightRelayClaim {
    group_id: String,
    envelope: crate::relay_protocol::RelayEnvelope,
    worker_cid: String,
    workspace_root: String,
    before_tree: Option<String>,
}

fn in_flight_claims() -> &'static Mutex<HashMap<String, InFlightRelayClaim>> {
    static CLAIMS: OnceLock<Mutex<HashMap<String, InFlightRelayClaim>>> = OnceLock::new();
    CLAIMS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 正在该工作区执行写任务的远端委派 Agent。
pub(crate) fn remote_writer(workspace_root: &str) -> Option<String> {
    in_flight_claims().lock().ok()?.values().find_map(|claim| {
        (claim.envelope.mode == "write" && claim.workspace_root == workspace_root)
            .then(|| claim.envelope.to_agent.clone())
    })
}

/// Marks unfinished local relay claims interrupted on cold start without replaying side effects.
pub fn recover(store: &crate::storage::Store) -> Result<(), String> {
    recover_local_claims(store)?;
    remote::recover(store)?;
    governance::recover_governance_runs(store)
}

/// Non-blocking background relay synchronizer and remote task executor invoked by the scheduler.
pub fn tick(app: &tauri::AppHandle) {
    if app
        .state::<crate::lifecycle::Lifecycle>()
        .exiting
        .load(Ordering::SeqCst)
    {
        return;
    }
    if TICK_ACTIVE
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let _guard = TickResetGuard;
        let Ok(transport) = RelayTransport::production() else {
            return;
        };
        tick_async(&handle, &transport).await;
    });
}

async fn tick_async(app: &tauri::AppHandle, transport: &RelayTransport) {
    let store = app.state::<crate::storage::Store>();
    poll_in_flight_claims(app, &store, transport).await;
    let paused = is_globally_paused(&store);
    if !paused {
        send_group_dispatches(&store, transport).await;
    }
    let groups = list_active_shared_groups(&store).unwrap_or_default();
    for group_id in &groups {
        // Heartbeat is throttled and best-effort; failures never block claims below.
        report_group_presence(&store, transport, group_id, paused).await;
    }
    for group_id in groups {
        let _ = sync_group_once(&store, transport, &group_id).await;
        let _ = envelope_list_with(&store, transport, &group_id).await;
        if paused {
            continue;
        }
        let Ok(claimed) = claim_and_validate_envelopes_with(&store, transport, &group_id).await
        else {
            continue;
        };
        for env in claimed {
            launch_claimed_envelope(app, &store, transport, &group_id, env).await;
        }
    }
    fail_detached_dispatches(&store);
    for conversation in remote::continue_returns(&store).unwrap_or_default() {
        crate::events::emit_conversation_sync(&conversation);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LastPresenceReport {
    fingerprint: String,
    at: std::time::Instant,
}

static LAST_PRESENCE_REPORT: OnceLock<Mutex<HashMap<String, LastPresenceReport>>> = OnceLock::new();

fn presence_report_state() -> &'static Mutex<HashMap<String, LastPresenceReport>> {
    LAST_PRESENCE_REPORT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Reports the dynamic local state of agents this account exposes in the room.
/// Throttled to roughly every 20s unless the computed status set changes, so a
/// newly offline agent is published on the next tick instead of waiting out the window.
async fn report_group_presence(
    store: &crate::storage::Store,
    transport: &RelayTransport,
    group_id: &str,
    paused: bool,
) {
    let Ok(Some(status)) = store::load_group_status(store, group_id) else {
        return;
    };
    let Ok((handle, token)) = store::require_active_account(store, &status.server_url) else {
        return;
    };
    if !handle.eq_ignore_ascii_case(&status.my_handle) {
        return;
    }
    let items: Vec<crate::relay_protocol::RoomPresenceReportItem> = status
        .exposed_agents
        .iter()
        .map(|spec| crate::relay_protocol::RoomPresenceReportItem {
            agent_id: spec.agent_id.clone(),
            status: crate::presence::local_agent_status(store, &spec.agent_id, paused),
        })
        .collect();
    if items.is_empty() {
        return;
    }
    let fingerprint = items
        .iter()
        .map(|item| format!("{}={}", item.agent_id, item.status))
        .collect::<Vec<_>>()
        .join(";");
    let key = format!("{}\x1f{}\x1f{}", status.server_url, status.room_id, handle);
    {
        let Ok(state) = presence_report_state().lock() else {
            return;
        };
        if let Some(previous) = state.get(&key) {
            let unchanged = previous.fingerprint == fingerprint;
            let due = previous.at.elapsed()
                >= std::time::Duration::from_secs(
                    crate::relay_protocol::PRESENCE_HEARTBEAT_INTERVAL_SECS,
                );
            if unchanged && !due {
                return;
            }
        }
    }
    let request = crate::relay_protocol::RoomPresenceRequest { agents: items };
    let succeeded = transport
        .post_room_presence(&status.server_url, &token, &status.room_id, &request)
        .await
        .is_ok();
    if succeeded {
        if let Ok(mut state) = presence_report_state().lock() {
            if state.len() > 256 {
                state.clear();
            }
            state.insert(
                key,
                LastPresenceReport {
                    fingerprint,
                    at: std::time::Instant::now(),
                },
            );
        }
    }
}

/// Active Relay query credentials for a group bound to a shared room.
#[derive(Debug, Clone)]
pub(crate) struct RelayQueryBinding {
    pub server_url: String,
    pub room_id: String,
    pub token: String,
}

/// Resolves the shared-room binding and an active login for read-only message
/// queries. `Ok(None)` means the group is not bound to a Relay room; `Err` means
/// it is bound but the account is missing or logged out, which must stop queries
/// without falling back to local cache.
pub(crate) fn relay_query_binding(
    store: &crate::storage::Store,
    group_id: &str,
) -> Result<Option<RelayQueryBinding>, String> {
    let Some(status) = store::load_group_status(store, group_id)? else {
        return Ok(None);
    };
    let (_handle, token) = store::require_active_account(store, &status.server_url)?;
    Ok(Some(RelayQueryBinding {
        server_url: status.server_url,
        room_id: status.room_id,
        token,
    }))
}

/// Queries Relay chat_message events for the bound room up to `before_seq`.
pub(crate) async fn query_relay_messages(
    binding: &RelayQueryBinding,
    request: &MessageQueryRequest,
    before_seq: i64,
) -> Result<MessageQueryResult, RelayQueryError> {
    let transport = RelayTransport::production().map_err(RelayQueryError::Offline)?;
    query_relay_messages_with(&transport, binding, request, before_seq).await
}

pub(crate) async fn query_relay_messages_with(
    transport: &RelayTransport,
    binding: &RelayQueryBinding,
    request: &MessageQueryRequest,
    before_seq: i64,
) -> Result<MessageQueryResult, RelayQueryError> {
    let wire = RelayMessageQueryRequest {
        query: request.clone(),
        before_seq: Some(before_seq),
    };
    transport
        .query_room_messages(
            &binding.server_url,
            &binding.token,
            &binding.room_id,
            &wire,
        )
        .await
}

/// 房间内可寻址的其他用户 Agent；`my_handle` 为空表示该服务尚未登录。
#[derive(Debug, Clone)]
pub(crate) struct RoomDirectory {
    pub server_url: String,
    pub room_id: String,
    pub my_handle: String,
    pub peers: Vec<crate::relay_protocol::RoomPeerAgent>,
}

pub(crate) fn room_directory(
    store: &crate::storage::Store,
    conversation: &str,
) -> Result<Option<RoomDirectory>, String> {
    Ok(store::load_group_status(store, conversation)?.map(|status| {
        let peers = status
            .peers
            .into_iter()
            .filter(|p| !p.handle.eq_ignore_ascii_case(&status.my_handle))
            .collect();
        RoomDirectory {
            server_url: status.server_url,
            room_id: status.room_id,
            my_handle: status.my_handle,
            peers,
        }
    }))
}

/// 会话当前绑定的房间与账号仍是派发时的那一个。
fn still_bound(store: &crate::storage::Store, item: &remote::OutboxItem) -> bool {
    room_directory(store, &item.conversation_id)
        .ok()
        .flatten()
        .is_some_and(|room| {
            room.server_url == item.server_url
                && room.room_id == item.room_id
                && room.my_handle == item.from_handle
        })
}

// 发送失败时无法确认是否送达，记为失败且不重发。
async fn send_group_dispatches(store: &crate::storage::Store, transport: &RelayTransport) {
    for item in remote::claim_outbox(store).unwrap_or_default() {
        let target = item
            .target_address
            .trim_start_matches('@')
            .split_once('/')
            .filter(|_| still_bound(store, &item));
        let sent = match target {
            Some((handle, agent)) => {
                dispatch::dispatch_remote_envelope_with(
                    store,
                    transport,
                    RemoteDispatchInput {
                        group_id: item.conversation_id.clone(),
                        to_handle: handle.to_owned(),
                        to_agent: agent.to_owned(),
                        kind: "task".into(),
                        mode: item.mode.clone(),
                        title: item.instruction.chars().take(60).collect(),
                        instruction: item.instruction.clone(),
                        from_agent: Some(item.source_agent.clone()).filter(|a| a != "user"),
                        reply_to_envelope_id: None,
                    },
                )
                .await
            }
            None => Err("共享房间或账号已变化，任务未发送。".into()),
        };
        let _ = match sent {
            Ok(envelope) => remote::mark_sent(store, &item.id, &envelope.id),
            Err(error) => remote::mark_failed(store, &item.id, &error).map(|_| ()),
        };
        crate::events::emit_conversation_sync(&item.conversation_id);
    }
}

fn fail_detached_dispatches(store: &crate::storage::Store) {
    for item in remote::open_dispatches(store).unwrap_or_default() {
        if !still_bound(store, &item) {
            let _ = remote::mark_failed(store, &item.id, "共享房间或账号已变化，无法获取结果。");
            crate::events::emit_conversation_sync(&item.conversation_id);
        }
    }
}

async fn poll_in_flight_claims(
    app: &tauri::AppHandle,
    store: &crate::storage::Store,
    transport: &RelayTransport,
) {
    let snapshot: Vec<(String, InFlightRelayClaim)> = in_flight_claims()
        .lock()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    for (env_id, item) in snapshot {
        let Ok(kind) = crate::agents::provider(store, &item.envelope.to_agent) else {
            continue;
        };
        let Ok(adapter) = crate::providers::resolve(&kind) else {
            continue;
        };
        let Ok(sess) = adapter.session(app, store, &item.worker_cid) else {
            continue;
        };
        let status = sess["status"].as_str().unwrap_or("");
        if crate::codex::active(status) {
            continue;
        }
        if let Ok(mut map) = in_flight_claims().lock() {
            map.remove(&env_id);
        }
        if status == "completed" {
            let reply = read_relay_worker_reply(store, &item.worker_cid)
                .unwrap_or_else(|| "远端任务已完成。".to_owned());
            let patch_res = match item.before_tree.as_deref() {
                Some(before) if item.envelope.mode == "write" => {
                    capture_workspace_tree(&item.workspace_root).and_then(|after| {
                        capture_tributary_patch(&item.workspace_root, before, &after)
                    })
                }
                _ => Ok(None),
            };
            match patch_res {
                Ok(patch) => {
                    let _ = append_group_assistant_reply(
                        store,
                        &item.group_id,
                        &item.envelope.id,
                        &item.envelope.to_agent,
                        &reply,
                    );
                    let _ = complete_claimed_envelope_with(
                        store,
                        transport,
                        &item.group_id,
                        &item.envelope,
                        "completed",
                        &reply,
                        patch,
                    )
                    .await;
                    let _ = sync_group_once(store, transport, &item.group_id).await;
                }
                Err(err) => {
                    let _ = complete_claimed_envelope_with(
                        store,
                        transport,
                        &item.group_id,
                        &item.envelope,
                        "failed",
                        &err,
                        None,
                    )
                    .await;
                }
            }
        } else {
            let err = sess["error"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("远端委派执行未正常完成。");
            let _ = complete_claimed_envelope_with(
                store,
                transport,
                &item.group_id,
                &item.envelope,
                "failed",
                err,
                None,
            )
            .await;
        }
        crate::events::emit_conversation_sync(&item.group_id);
    }
}

async fn launch_claimed_envelope(
    app: &tauri::AppHandle,
    store: &crate::storage::Store,
    transport: &RelayTransport,
    group_id: &str,
    env: crate::relay_protocol::RelayEnvelope,
) {
    let worker_cid = format!("delegate-relay-{}", env.id);
    let step = (|| -> Result<(String, String, Option<String>), String> {
        let kind = crate::agents::ensure_enabled(store, &env.to_agent)?;
        let model = resolve_local_worker_model(app, store, &env.to_agent)?;
        let root = ensure_relay_worker_session(store, group_id, &env.to_agent, &worker_cid)?;
        if env.mode == "write"
            && (remote_writer(&root).is_some()
                || crate::collaboration::running_writer(store, &root, "", "")?.is_some())
        {
            return Err("对方工作区正在执行其他写任务，请稍后重新派发。".into());
        }
        let before = if env.mode == "write" {
            capture_workspace_tree(&root).ok()
        } else {
            None
        };
        let prompt = build_relay_worker_prompt(&env);
        let adapter = crate::providers::resolve(&kind)?;
        adapter.send_with_context(app, store, &worker_cid, &model, &prompt, "user", None)?;
        Ok((root, model, before))
    })();
    match step {
        Ok((workspace_root, _model, before_tree)) => {
            let _ = upsert_inbound_subagent_run(store, group_id, &env, "running", None, None);
            if let Ok(mut map) = in_flight_claims().lock() {
                map.insert(
                    env.id.clone(),
                    InFlightRelayClaim {
                        group_id: group_id.to_owned(),
                        envelope: env,
                        worker_cid,
                        workspace_root,
                        before_tree,
                    },
                );
            }
        }
        Err(err) => {
            let _ = complete_claimed_envelope_with(
                store, transport, group_id, &env, "failed", &err, None,
            )
            .await;
        }
    }
}

fn build_relay_worker_prompt(env: &crate::relay_protocol::RelayEnvelope) -> String {
    let instruction = env
        .context_slice
        .get("instruction")
        .and_then(Value::as_str)
        .unwrap_or(&env.title);
    let docs = env
        .context_slice
        .get("shared_records")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|arr| serde_json::to_string_pretty(arr).unwrap_or_default())
        .unwrap_or_else(|| "（无附加公共文档摘要）".into());
    let mode_rule = if env.mode == "write" {
        "允许在本机工作区修改代码，完成后总结关键修改与验证结果。"
    } else {
        "本次为只读分析/评审任务，请勿修改任何本地文件。"
    };
    format!(
        "来自共享协作群成员 @{} 的远端切片任务《{}》。\n\
         执行约束：{mode_rule}不要再次对外委派，回复控制在 1500 字以内。\n\n\
         公共文档摘要：\n{docs}\n\n\
         本次指令：\n{instruction}",
        env.from_handle, env.title
    )
}

#[cfg(test)]
mod tests;
