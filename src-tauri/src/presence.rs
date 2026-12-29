use crate::agents;
use crate::providers::ACTIVE_SESSION_STATUSES;
use crate::storage::Store;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Dynamic local availability states shown in member panels and reported to Relay.
pub const LOCAL_STATUS_ONLINE: &str = "online";
pub const LOCAL_STATUS_OFFLINE: &str = "offline";
pub const LOCAL_STATUS_UNKNOWN: &str = "unknown";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalAgentPresence {
    pub agent_id: String,
    pub status: String,
    /// User-facing explanation of the probe outcome.
    pub reason: String,
    pub checked_at: String,
}

/// Facts gathered from local registry rows and cheap, read-only runtime checks.
/// Kept as plain data so the decision rules can be verified without spawning any
/// vendor process or touching configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPresenceInputs {
    pub enabled: bool,
    pub registration_state: String,
    pub availability: String,
    pub error: Option<String>,
    /// `Some(true/false)` when an executable path is known and was checked,
    /// `None` when no executable path was recorded.
    pub executable_ok: Option<bool>,
    /// `Some(true/false)` for API members whose configuration was checked.
    pub api_config_ok: Option<bool>,
    pub active_session: bool,
    pub dispatch_paused: bool,
}

/// Returns `(status, reason)` using lightweight health signals only.
pub fn evaluate_local_presence(inputs: &LocalPresenceInputs) -> (&'static str, &'static str) {
    if inputs.dispatch_paused {
        return (LOCAL_STATUS_OFFLINE, "已暂停派发，暂不调度新任务");
    }
    if !inputs.enabled {
        return (LOCAL_STATUS_OFFLINE, "已停用");
    }
    if inputs.registration_state != "active" {
        return (LOCAL_STATUS_OFFLINE, "尚未完成接入或已移除");
    }
    if inputs.availability == "unavailable" {
        return (LOCAL_STATUS_OFFLINE, "运行组件不可用");
    }
    if inputs.availability == "degraded" || inputs.error.is_some() {
        return (LOCAL_STATUS_OFFLINE, "运行组件异常或需要登录");
    }
    if inputs.active_session {
        return (LOCAL_STATUS_ONLINE, "当前正在执行任务");
    }
    if let Some(ok) = inputs.api_config_ok {
        return if ok {
            (LOCAL_STATUS_ONLINE, "接口配置可用")
        } else {
            (LOCAL_STATUS_OFFLINE, "接口配置缺少地址或密钥")
        };
    }
    if let Some(ok) = inputs.executable_ok {
        return if ok {
            (LOCAL_STATUS_ONLINE, "运行组件可执行文件可用")
        } else {
            (LOCAL_STATUS_OFFLINE, "运行组件可执行文件不可用")
        };
    }
    if inputs.availability == "ready" {
        return (
            LOCAL_STATUS_UNKNOWN,
            "仅有历史就绪记录，缺少可验证的运行组件信息",
        );
    }
    (LOCAL_STATUS_UNKNOWN, "等待运行组件探测")
}

/// Checks that `path` points to an existing executable file.
/// Returns `None` when the path is empty or metadata cannot be read.
pub fn check_executable(path: &str) -> Option<bool> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    let Ok(meta) = std::fs::metadata(path) else {
        return Some(false);
    };
    if !meta.is_file() {
        return Some(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        Some(true)
    }
}

fn dispatch_paused(store: &Store) -> Result<bool, String> {
    let paused: Option<i64> = store
        .connect()?
        .query_row("SELECT paused FROM app_controls WHERE id = 1", [], |r| {
            r.get(0)
        })
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(paused.unwrap_or(0) != 0)
}

fn has_active_session(store: &Store, provider_kind: &str) -> bool {
    let Ok(table) = agents::session_table(provider_kind) else {
        return false;
    };
    let Ok(conn) = store.connect() else {
        return false;
    };
    let sql =
        format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE status IN {ACTIVE_SESSION_STATUSES})");
    conn.query_row(&sql, [], |r| r.get::<_, bool>(0))
        .unwrap_or(false)
}

fn api_config_ok(store: &Store, agent_id: &str) -> Option<bool> {
    let cfg = crate::api_agent::load_config(store, agent_id).ok()?;
    let base_ok = !cfg.base_url.trim().is_empty();
    let key_ok = crate::api_agent::resolve_api_key(&cfg.api_key).is_ok();
    Some(base_ok && key_ok)
}

fn checked_at_now(store: &Store) -> String {
    store
        .connect()
        .ok()
        .and_then(|c| {
            c.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
                r.get::<_, String>(0)
            })
            .ok()
        })
        .unwrap_or_default()
}

fn evaluate_agent(store: &Store, agent: &agents::Agent, paused: bool) -> LocalAgentPresence {
    let is_api = agent.provider_kind == "api";
    let executable_ok = if is_api {
        None
    } else {
        agent.executable_path.as_deref().and_then(check_executable)
    };
    let api_config_ok = if is_api {
        api_config_ok(store, &agent.id)
    } else {
        None
    };
    let inputs = LocalPresenceInputs {
        enabled: agent.enabled,
        registration_state: agent.registration_state.clone(),
        availability: agent.availability.clone(),
        error: agent.error.clone().filter(|s| !s.trim().is_empty()),
        executable_ok,
        api_config_ok,
        active_session: has_active_session(store, &agent.provider_kind),
        dispatch_paused: paused,
    };
    let (status, reason) = evaluate_local_presence(&inputs);
    LocalAgentPresence {
        agent_id: agent.id.clone(),
        status: status.to_owned(),
        reason: reason.to_owned(),
        checked_at: checked_at_now(store),
    }
}

/// Read-only status for the requested local agents (optionally limited to a group's members).
pub fn local_presence_list(
    store: &Store,
    group_id: Option<&str>,
) -> Result<Vec<LocalAgentPresence>, String> {
    let paused = dispatch_paused(store)?;
    let members = match group_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => Some(store.group(id)?.members),
        None => None,
    };
    let agents = agents::list(store)?;
    Ok(agents
        .iter()
        .filter(|a| members.as_ref().is_none_or(|m| m.contains(&a.id)))
        .map(|agent| evaluate_agent(store, agent, paused))
        .collect())
}

/// Status used for Relay presence heartbeats: only the dynamic state is reported.
pub fn local_agent_status(store: &Store, agent_id: &str, paused: bool) -> String {
    match agents::list(store)
        .ok()
        .and_then(|list| list.into_iter().find(|a| a.id == agent_id))
    {
        Some(agent) => evaluate_agent(store, &agent, paused).status,
        None => LOCAL_STATUS_OFFLINE.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_inputs() -> LocalPresenceInputs {
        LocalPresenceInputs {
            enabled: true,
            registration_state: "active".into(),
            availability: "ready".into(),
            error: None,
            executable_ok: Some(true),
            api_config_ok: None,
            active_session: false,
            dispatch_paused: false,
        }
    }

    #[test]
    fn disabled_paused_or_failed_runtime_never_reports_online() {
        let mut disabled = base_inputs();
        disabled.enabled = false;
        assert_eq!(evaluate_local_presence(&disabled).0, LOCAL_STATUS_OFFLINE);

        let mut paused = base_inputs();
        paused.dispatch_paused = true;
        assert_eq!(evaluate_local_presence(&paused).0, LOCAL_STATUS_OFFLINE);

        let mut unavailable = base_inputs();
        unavailable.availability = "unavailable".into();
        assert_eq!(
            evaluate_local_presence(&unavailable).0,
            LOCAL_STATUS_OFFLINE
        );

        let mut degraded = base_inputs();
        degraded.availability = "degraded".into();
        assert_eq!(evaluate_local_presence(&degraded).0, LOCAL_STATUS_OFFLINE);

        let mut errored = base_inputs();
        errored.error = Some("boom".into());
        assert_eq!(evaluate_local_presence(&errored).0, LOCAL_STATUS_OFFLINE);

        let mut revoked = base_inputs();
        revoked.registration_state = "revoked".into();
        assert_eq!(evaluate_local_presence(&revoked).0, LOCAL_STATUS_OFFLINE);
    }

    #[test]
    fn lightweight_checks_define_online_and_offline() {
        assert_eq!(
            evaluate_local_presence(&base_inputs()).0,
            LOCAL_STATUS_ONLINE
        );

        let missing = LocalPresenceInputs {
            executable_ok: Some(false),
            ..base_inputs()
        };
        assert_eq!(evaluate_local_presence(&missing).0, LOCAL_STATUS_OFFLINE);

        let api_ok = LocalPresenceInputs {
            executable_ok: None,
            api_config_ok: Some(true),
            ..base_inputs()
        };
        assert_eq!(evaluate_local_presence(&api_ok).0, LOCAL_STATUS_ONLINE);

        let api_missing_key = LocalPresenceInputs {
            executable_ok: None,
            api_config_ok: Some(false),
            ..base_inputs()
        };
        assert_eq!(
            evaluate_local_presence(&api_missing_key).0,
            LOCAL_STATUS_OFFLINE
        );
    }

    #[test]
    fn missing_signal_is_unknown_rather_than_online() {
        let no_executable = LocalPresenceInputs {
            executable_ok: None,
            ..base_inputs()
        };
        assert_eq!(
            evaluate_local_presence(&no_executable).0,
            LOCAL_STATUS_UNKNOWN
        );

        let checking = LocalPresenceInputs {
            availability: "checking".into(),
            executable_ok: None,
            ..base_inputs()
        };
        assert_eq!(evaluate_local_presence(&checking).0, LOCAL_STATUS_UNKNOWN);
    }

    #[test]
    fn active_session_is_online_even_without_executable_check() {
        let running = LocalPresenceInputs {
            executable_ok: None,
            active_session: true,
            ..base_inputs()
        };
        assert_eq!(evaluate_local_presence(&running).0, LOCAL_STATUS_ONLINE);
    }

    #[test]
    fn check_executable_requires_existing_executable_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agent-cli");
        std::fs::write(&file, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(check_executable(&file.to_string_lossy()), Some(false));
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(check_executable(&file.to_string_lossy()), Some(true));
        }
        #[cfg(not(unix))]
        assert_eq!(check_executable(&file.to_string_lossy()), Some(true));
        assert_eq!(
            check_executable(&dir.path().join("missing").to_string_lossy()),
            Some(false)
        );
        assert_eq!(check_executable("   "), None);
    }
}
