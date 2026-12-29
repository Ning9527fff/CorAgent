use super::*;
use crate::message_query::OMITTED_CONTROL_BLOCK;

struct HostFixture {
    _dir: tempfile::TempDir,
    store: Store,
    conversation: String,
    thread: String,
    turn: String,
    task_id: String,
}

fn host_fixture() -> HostFixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.sqlite")).unwrap();
    let group = store
        .create_group_in(
            "query",
            vec!["codex".into(), "deepseek".into()],
            None,
            &dir.path().join("groups"),
        )
        .unwrap();
    let task_id = format!("task-{}", uuid::Uuid::new_v4());
    let thread = format!("thread-{}", uuid::Uuid::new_v4());
    let turn = format!("turn-{}", uuid::Uuid::new_v4());
    {
        let conn = store.connect().unwrap();
        conn.execute(
            "INSERT INTO group_tasks(id,conversation_id,objective,status,current_agent,codex_model,deepseek_model,pending_prompt,max_turns) VALUES(?1,?2,'query','running','codex','model','model','',3)",
            params![&task_id, &group.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO group_task_inputs(task_id,message_id,target_agent,model,text,source_agent,status,generation)
             VALUES(?1,'logical-turn-1','codex','model','query','user','delivered',0)",
            [&task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO group_task_members(task_id,agent,model,status,source_message) VALUES(?1,'codex','model','running','logical-turn-1')",
            [&task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO codex_sessions(conversation_id,thread_id,model,runtime_version,provider,status,turn_id) VALUES(?1,?2,'model','ver','mock','running',?3)",
            params![&group.id, &thread, &turn],
        )
        .unwrap();
    }
    HostFixture {
        _dir: dir,
        store,
        conversation: group.id,
        thread,
        turn,
        task_id,
    }
}

/// Clears only this fixture's call budgets and duplicate cache between
/// independent assertions; other concurrently running tests keep their state.
fn allow_more_calls(fixture: &HostFixture) {
    let (lock, _) = call_cache();
    if let Ok(mut cache) = lock.lock() {
        let thread_prefix = format!("{}:", fixture.thread);
        cache.entries.retain(|key, _| !key.starts_with(&thread_prefix));
        let budget_prefix = format!("{}:codex:", fixture.task_id);
        cache.budgets.retain(|key, _| !key.starts_with(&budget_prefix));
    }
}

impl HostFixture {
    fn current_cutoff(&self) -> i64 {
        self.store
            .connect()
            .unwrap()
            .query_row(
                "SELECT COALESCE(MAX(sequence),0) FROM codex_messages WHERE conversation_id=?1",
                [&self.conversation],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn bind(&self) {
        let cutoff = self.current_cutoff();
        register_turn_binding(
            &self.store.path,
            &self.conversation,
            "codex",
            &self.thread,
            &self.turn,
            cutoff,
        );
    }

    fn add(&self, role: &str, agent: &str, text: &str) -> String {
        self.add_with_item(role, agent, &uuid::Uuid::new_v4().to_string(), text)
    }

    fn add_with_item(&self, role: &str, agent: &str, item_id: &str, text: &str) -> String {
        self.store
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO codex_messages(conversation_id,item_id,role,text,agent) VALUES(?1,?2,?3,?4,?5)",
                params![self.conversation, item_id, role, text, agent],
            )
            .unwrap();
        item_id.to_owned()
    }

    fn raw_call(&self, call_id: &str, arguments: Value) -> Value {
        let params = json!({
            "threadId": self.thread,
            "turnId": self.turn,
            "callId": call_id,
            "tool": "query_messages",
            "namespace": null,
            "arguments": arguments,
        });
        match prepare_tool_call(&self.store.path, &params) {
            Ok(prepared) => {
                if let Some(duplicate) = prepared.duplicate {
                    return duplicate;
                }
                complete_tool_call(&self.store.path, &prepared)
            }
            Err(message) => tool_error_result(&message),
        }
    }

    fn query(&self, call_id: &str, arguments: Value) -> MessageQueryResult {
        let result = self.raw_call(call_id, arguments);
        assert_eq!(
            result["success"], true,
            "tool call failed: {}",
            result["errorMessage"]
        );
        serde_json::from_str(result["contentItems"][0]["text"].as_str().unwrap()).unwrap()
    }
}


fn raw_call_for(
    fixture: &HostFixture,
    thread: &str,
    turn: &str,
    call_id: &str,
    arguments: Value,
) -> Value {
    let params = json!({
        "threadId": thread,
        "turnId": turn,
        "callId": call_id,
        "tool": "query_messages",
        "namespace": null,
        "arguments": arguments,
    });
    match prepare_tool_call(&fixture.store.path, &params) {
        Ok(prepared) => {
            if let Some(duplicate) = prepared.duplicate {
                return duplicate;
            }
            complete_tool_call(&fixture.store.path, &prepared)
        }
        Err(message) => tool_error_result(&message),
    }
}

#[test]
fn local_get_continues_long_multibyte_text_by_character_offset_and_respects_turn_cutoff() {
    let fixture = host_fixture();
    let long = "中文长消息分片测试。".repeat(400);
    let long_id = fixture.add("assistant", "codex", &long);
    fixture.bind();
    let future_id = fixture.add("user", "codex", "截止之后的新消息");

    allow_more_calls(&fixture);
    let first = fixture.query(
        "get-long-1",
        json!({ "action": "get", "ids": [long_id] }),
    );
    assert_eq!(first.source, "local");
    assert!(first.complete);
    assert!(first.truncated);
    let item = &first.items[0];
    assert_eq!(item.source, "local");
    assert_eq!(item.id, long_id);
    assert!(item.local_seq.is_some());
    assert!(item.truncated);
    assert!(item.text.len() <= crate::message_query::MAX_BODY_BYTES);
    assert!(item.text.is_char_boundary(item.text.len()));
    let mut assembled = item.text.clone();
    let mut next = item.next_offset_chars.expect("long text continues");
    let mut guard = 0;
    while guard < 100 {
        guard += 1;
        let page = fixture.query(
            &format!("get-long-cont-{guard}"),
            json!({ "action": "get", "ids": [long_id], "offset_chars": next }),
        );
        let piece = &page.items[0];
        assembled.push_str(&piece.text);
        match piece.next_offset_chars {
            Some(offset) => next = offset,
            None => break,
        }
    }
    assert_eq!(assembled, long);

    // The cutoff excludes messages appended after the binding was captured.
    allow_more_calls(&fixture);
    let missing = fixture.query(
        "get-future",
        json!({ "action": "get", "ids": [future_id] }),
    );
    assert!(missing.items.is_empty());
    assert_eq!(missing.missing_ids, vec![future_id]);
}

#[test]
fn local_list_paginates_with_local_cursor_limit_clamp_and_filters() {
    let fixture = host_fixture();
    let mut ids = Vec::new();
    for index in 0..12 {
        let role = if index % 3 == 0 { "user" } else { "assistant" };
        let agent = if role == "user" { "codex" } else if index % 2 == 0 { "codex" } else { "deepseek" };
        ids.push(fixture.add(role, agent, &format!("消息 {index}")));
    }
    fixture.bind();

    allow_more_calls(&fixture);
    let first = fixture.query("list-default", json!({ "action": "list" }));
    assert_eq!(first.items.len(), 10);
    assert_eq!(first.source, "local");
    let cursor = first.next_cursor.clone().expect("more local pages");
    assert!(cursor.starts_with("local:"));
    allow_more_calls(&fixture);
    let second = fixture.query(
        "list-next",
        json!({ "action": "list", "after": cursor }),
    );
    assert_eq!(second.items.len(), 2);
    assert!(second.next_cursor.is_none());
    let combined: Vec<String> = first
        .items
        .iter()
        .chain(second.items.iter())
        .map(|item| item.id.clone())
        .collect();
    assert_eq!(combined, ids);

    allow_more_calls(&fixture);
    let clamped = fixture.query(
        "list-clamp",
        json!({ "action": "list", "limit": 999 }),
    );
    assert_eq!(clamped.items.len(), 12);

    allow_more_calls(&fixture);
    let deepseek_only = fixture.query(
        "list-member",
        json!({ "action": "list", "member": "deepseek" }),
    );
    assert!(deepseek_only.items.len() > 0);
    assert!(deepseek_only
        .items
        .iter()
        .all(|item| item.sender == "@deepseek"));

    allow_more_calls(&fixture);
    let user_only = fixture.query(
        "list-user",
        json!({ "action": "list", "member": "user" }),
    );
    assert_eq!(user_only.items.len(), 4);
    assert!(user_only
        .items
        .iter()
        .all(|item| item.sender == "[用户]"));

    // Time filters compare ISO timestamps stored on the rows.
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE codex_messages SET created_at='2026-01-01T00:00:00.000Z' WHERE item_id IN (?1,?2)",
            params![ids[0], ids[1]],
        )
        .unwrap();
    allow_more_calls(&fixture);
    let ranged = fixture.query(
        "list-range",
        json!({
            "action": "list",
            "since": "2025-12-31T00:00:00.000Z",
            "until": "2026-01-02T00:00:00.000Z"
        }),
    );
    assert_eq!(ranged.items.len(), 2);
}

#[test]
fn local_search_recalls_short_chinese_and_returns_bounded_cursor() {
    let fixture = host_fixture();
    for index in 0..5 {
        fixture.add(
            "assistant",
            "codex",
            &format!("关于定价口径的讨论 {index}：短中文命中"),
        );
    }
    fixture.add("assistant", "codex", "与检索无关的消息");
    let long_hit = format!("前缀{}后缀", "定价".to_owned() + &"很长内容".repeat(600));
    fixture.add("user", "codex", &long_hit);
    fixture.bind();

    allow_more_calls(&fixture);
    let first = fixture.query(
        "search-1",
        json!({ "action": "search", "query": "定价", "limit": 2 }),
    );
    assert_eq!(first.items.len(), 2);
    assert!(first.items.iter().all(|item| item.text.contains("定价")));
    let cursor = first.next_cursor.clone().expect("more matches");
    assert!(cursor.starts_with("local:"));
    let mut total = first.items.len();
    let mut next = Some(cursor);
    let mut guard = 0;
    while let Some(cursor) = next {
        guard += 1;
        assert!(guard < 20);
        allow_more_calls(&fixture);
        let page = fixture.query(
            &format!("search-more-{guard}"),
            json!({ "action": "search", "query": "定价", "limit": 2, "after": cursor }),
        );
        for item in &page.items {
            assert!(item.text.len() <= crate::message_query::SEARCH_SNIPPET_MAX_BYTES + "…".len());
            assert!(item.text.is_char_boundary(item.text.len()));
        }
        total += page.items.len();
        next = page.next_cursor.clone();
    }
    assert_eq!(total, 6);

    allow_more_calls(&fixture);
    let none = fixture.query(
        "search-none",
        json!({ "action": "search", "query": "不存在的关键词" }),
    );
    assert!(none.items.is_empty());
    assert!(none.next_cursor.is_none());
}

#[test]
fn public_view_hides_control_blocks_runtime_prompts_tools_and_private_receipts() {
    let fixture = host_fixture();
    let public_user = fixture.add("user", "codex", "公开问题正文");
    let mixed = fixture.add(
        "assistant",
        "codex",
        "答案前半\n```agentcrew-dispatch\n{\"to\":\"codex\",\"instruction\":\"机密关键词\"}\n```\n答案后半",
    );
    fixture.add("assignment", "codex", "运行时派发提示 机密关键词");
    fixture.add("tool", "codex", "工具输出 机密关键词");
    fixture.add("thinking", "codex", "思考内容 机密关键词");
    fixture.add("system", "codex", "系统提示 机密关键词");
    fixture.add("workspace", "codex", "工作区快照 机密关键词");
    fixture.add("task_start", "codex", "running");
    fixture.add("task_end", "codex", "completed");
    fixture.add(
        "assistant",
        "codex",
        "```agentcrew-review-result\n机密关键词\n```",
    );
    fixture.bind();

    allow_more_calls(&fixture);
    let listed = fixture.query("list-public", json!({ "action": "list", "limit": 30 }));
    let ids: Vec<String> = listed.items.iter().map(|item| item.id.clone()).collect();
    assert_eq!(ids, vec![public_user.clone(), mixed.clone()]);
    let mixed_item = listed.items.iter().find(|i| i.id == mixed).unwrap();
    assert!(mixed_item.text.contains(OMITTED_CONTROL_BLOCK));
    assert!(!mixed_item.text.contains("机密关键词"));
    assert!(mixed_item.text.contains("答案前半"));
    assert!(mixed_item.text.contains("答案后半"));

    allow_more_calls(&fixture);
    let searched = fixture.query(
        "search-private",
        json!({ "action": "search", "query": "机密关键词" }),
    );
    assert!(searched.items.is_empty());
}

#[test]
fn tool_call_rejects_unknown_fields_bad_limits_expired_turns_and_non_group_chats() {
    let fixture = host_fixture();
    fixture.add("user", "codex", "公开消息");
    fixture.bind();

    let unknown = fixture.raw_call("bad-unknown", json!({ "action": "list", "room_id": "other" }));
    assert_eq!(unknown["success"], false);
    let too_many = fixture.raw_call(
        "bad-ids",
        json!({ "action": "get", "ids": ["1","2","3","4","5","6"] }),
    );
    assert_eq!(too_many["success"], false);
    let zero_limit = fixture.raw_call("bad-limit", json!({ "action": "list", "limit": 0 }));
    assert_eq!(zero_limit["success"], false);
    let bad_cursor = fixture.raw_call("bad-cursor", json!({ "action": "list", "after": "99" }));
    assert_eq!(bad_cursor["success"], false);
    let empty_query = fixture.raw_call("bad-query", json!({ "action": "search", "query": "  " }));
    assert_eq!(empty_query["success"], false);

    // Cancelled / replaced session turn is rejected.
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE codex_sessions SET status='cancel_requested' WHERE thread_id=?1",
            [&fixture.thread],
        )
        .unwrap();
    let cancelled = fixture.raw_call("cancelled", json!({ "action": "list" }));
    assert_eq!(cancelled["success"], false);
    assert!(cancelled["errorMessage"].as_str().unwrap().contains("停止"));

    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE codex_sessions SET status='running', turn_id='other-turn' WHERE thread_id=?1",
            [&fixture.thread],
        )
        .unwrap();
    let wrong_turn = fixture.raw_call("wrong-turn", json!({ "action": "list" }));
    assert_eq!(wrong_turn["success"], false);

    // Single-chat (non group) conversations never negotiate the tool.
    let project = fixture
        .store
        .add_project(fixture._dir.path().to_str().unwrap())
        .unwrap();
    assert!(!tool_enabled_for_conversation(&fixture.store, &project.id));
    assert!(tool_enabled_for_conversation(&fixture.store, &fixture.conversation));

    // After a turn finishes its binding is forgotten.
    forget_thread_bindings(&fixture.thread);
    let expired = fixture.raw_call("expired", json!({ "action": "list" }));
    assert_eq!(expired["success"], false);
}

#[test]
fn call_budget_is_two_per_task_member_across_retries_and_duplicates_are_idempotent() {
    let fixture = host_fixture();
    fixture.add("user", "codex", "公开消息");
    fixture.bind();

    let first = fixture.raw_call("budget-1", json!({ "action": "list" }));
    assert_eq!(first["success"], true);
    let duplicate = fixture.raw_call("budget-1", json!({ "action": "list" }));
    assert_eq!(duplicate, first);
    let second = fixture.raw_call("budget-2", json!({ "action": "list" }));
    assert_eq!(second["success"], true);
    let third = fixture.raw_call("budget-3", json!({ "action": "list" }));
    assert_eq!(third["success"], false);
    assert!(third["errorMessage"].as_str().unwrap().contains("最多允许"));

    // Simulate a retry with a fresh thread/turn for the same task and member:
    // the cumulative budget must not reset.
    forget_thread_bindings(&fixture.thread);
    let retry_thread = format!("thread-retry-{}", uuid::Uuid::new_v4());
    let retry_turn = format!("turn-retry-{}", uuid::Uuid::new_v4());
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE codex_sessions SET thread_id=?1, turn_id=?2, status='running' WHERE conversation_id=?3",
            params![&retry_thread, &retry_turn, &fixture.conversation],
        )
        .unwrap();
    register_turn_binding(
        &fixture.store.path,
        &fixture.conversation,
        "codex",
        &retry_thread,
        &retry_turn,
        fixture.current_cutoff(),
    );
    let params = json!({
        "threadId": retry_thread,
        "turnId": retry_turn,
        "callId": "budget-retry",
        "tool": "query_messages",
        "namespace": null,
        "arguments": { "action": "list" },
    });
    let rejected = prepare_tool_call(&fixture.store.path, &params);
    assert!(rejected.is_err());
    assert!(rejected.unwrap_err().contains("最多允许"));
}

#[test]
fn relay_bound_query_stops_on_auth_failure_and_degrades_to_local_cache_when_offline() {
    let fixture = host_fixture();
    let own = fixture.add("assistant", "codex", "本机已发送消息");
    let remote = fixture.add_with_item(
        "assistant",
        "@bob/codex",
        "remote:room-query-test:3",
        "远端镜像消息",
    );
    {
        let conn = fixture.store.connect().unwrap();
        conn.execute(
            "INSERT INTO relay_shared_groups(group_id,server_url,room_id,room_name,last_event_seq) VALUES(?1,'http://127.0.0.1:1','room-query-test','协作房间',3)",
            [&fixture.conversation],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO relay_accounts(server_url,user_id,handle,display_name,auth_token,active) VALUES('http://127.0.0.1:1','u1','alice','Alice','token-1',1)",
            [],
        )
        .unwrap();
    }
    fixture.bind();

    // The first page covers local messages only; the Relay cursor continues remotely.
    allow_more_calls(&fixture);
    let local_page = fixture.query("relay-local-page", json!({ "action": "list" }));
    assert_eq!(local_page.items.len(), 1);
    assert_eq!(local_page.items[0].id, own);
    assert_eq!(local_page.next_cursor.as_deref(), Some("relay:0"));

    // Unreachable Relay after a Relay cursor: only mirrors of the bound room
    // within the captured Relay cutoff are served (own local rows belong to the
    // local cursor pages, not the Relay cache page).
    let offline = fixture.query(
        "relay-offline",
        json!({ "action": "list", "after": "relay:0" }),
    );
    assert!(!offline.complete);
    assert!(offline.warning.as_deref().unwrap().contains("授权"));
    let ids: Vec<String> = offline.items.iter().map(|item| item.id.clone()).collect();
    assert_eq!(ids, vec![remote.clone()]);
    let mirror = offline.items.iter().find(|i| i.id == remote).unwrap();
    assert_eq!(mirror.source, "relay_cache");
    assert_eq!(mirror.room_id.as_deref(), Some("room-query-test"));
    assert_eq!(mirror.relay_seq, Some(3));
    assert!(mirror.local_seq.is_none());

    // Identity switch on the same Relay server must stop mirror access too.
    allow_more_calls(&fixture);
    fixture
        .store
        .connect()
        .unwrap()
        .execute("UPDATE relay_accounts SET handle='mallory'", [])
        .unwrap();
    let switched = fixture.raw_call("relay-identity", json!({ "action": "list" }));
    assert_eq!(switched["success"], false);
    assert!(switched["errorMessage"].as_str().unwrap().contains("身份"));
    fixture
        .store
        .connect()
        .unwrap()
        .execute("UPDATE relay_accounts SET handle='alice'", [])
        .unwrap();

    // Logged-out account must stop instead of falling back to local cache.
    allow_more_calls(&fixture);
    fixture
        .store
        .connect()
        .unwrap()
        .execute("UPDATE relay_accounts SET active=0", [])
        .unwrap();
    let stopped = fixture.raw_call("relay-auth-off", json!({ "action": "list" }));
    assert_eq!(stopped["success"], false);
    assert!(stopped["errorMessage"].as_str().unwrap().contains("鉴权"));

    // Rebinding the group to a different room stops queries as well.
    fixture
        .store
        .connect()
        .unwrap()
        .execute("UPDATE relay_accounts SET active=1", [])
        .unwrap();
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE relay_shared_groups SET room_id='room-other' WHERE group_id=?1",
            [&fixture.conversation],
        )
        .unwrap();
    let rebound = fixture.raw_call("relay-rebound", json!({ "action": "list" }));
    assert_eq!(rebound["success"], false);
    assert!(rebound["errorMessage"].as_str().unwrap().contains("房间绑定"));
}

fn insert_relay_binding(fixture: &HostFixture, room_id: &str, cutoff: i64, handle: &str) {
    insert_relay_binding_for(fixture, "http://127.0.0.1:1", room_id, cutoff, handle);
}

fn insert_relay_binding_for(
    fixture: &HostFixture,
    server_url: &str,
    room_id: &str,
    cutoff: i64,
    handle: &str,
) {
    let conn = fixture.store.connect().unwrap();
    conn.execute(
        "DELETE FROM relay_shared_groups WHERE group_id=?1",
        [&fixture.conversation],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO relay_shared_groups(group_id,server_url,room_id,room_name,last_event_seq) VALUES(?1,?2,?3,'协作房间',?4)",
        params![&fixture.conversation, server_url, room_id, cutoff],
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO relay_accounts(server_url,user_id,handle,display_name,auth_token,active) VALUES(?1,'u1',?2,'Alice','token-1',1)",
        params![server_url, handle],
    )
    .unwrap();
}

#[test]
fn offline_mirrors_are_scoped_to_current_room_identity_and_relay_cutoff_with_resumable_pages() {
    let fixture = host_fixture();
    let local_a = fixture.add("assistant", "codex", "本机消息 A");
    let local_b = fixture.add("assistant", "codex", "本机消息 B");
    fixture.add_with_item("user", "@bob", "remote:room-query-test:1", "远端用户 1");
    fixture.add_with_item("assistant", "@bob/codex", "remote:room-query-test:2", "远端助手 2");
    fixture.add_with_item("assistant", "@bob/codex", "remote:room-query-test:4", "远端助手 4");
    fixture.add_with_item("assistant", "@bob/codex", "remote:room-query-test:9", "超出截止 9");
    fixture.add_with_item("assistant", "@bob/codex", "remote:room-old:2", "旧房间镜像");
    insert_relay_binding(&fixture, "room-query-test", 5, "alice");
    fixture.bind();

    // Advance past all local rows; the unchanged room may still read its cached
    // mirrors within the captured Relay cutoff (and nothing else).
    let last_local_seq: i64 = fixture
        .store
        .connect()
        .unwrap()
        .query_row(
            "SELECT MAX(sequence) FROM codex_messages WHERE conversation_id=?1 AND item_id NOT LIKE 'remote:%'",
            [&fixture.conversation],
            |r| r.get(0),
        )
        .unwrap();
    let _ = (local_a, local_b);

    allow_more_calls(&fixture);
    let first = fixture.query(
        "offline-local-page",
        json!({ "action": "list", "after": format!("local:{last_local_seq}"), "limit": 2 }),
    );
    assert!(!first.complete);
    let first_ids: Vec<String> = first.items.iter().map(|i| i.id.clone()).collect();
    assert_eq!(
        first_ids,
        vec![
            "remote:room-query-test:1".to_owned(),
            "remote:room-query-test:2".to_owned()
        ]
    );
    let cursor = first.next_cursor.clone().expect("more cached mirrors");
    assert!(cursor.starts_with("local:"));

    allow_more_calls(&fixture);
    let second = fixture.query(
        "offline-local-page-2",
        json!({ "action": "list", "after": cursor, "limit": 2 }),
    );
    let second_ids: Vec<String> = second.items.iter().map(|i| i.id.clone()).collect();
    assert_eq!(second_ids, vec!["remote:room-query-test:4".to_owned()]);
    assert!(second
        .items
        .iter()
        .all(|i| i.source == "relay_cache" && i.room_id.as_deref() == Some("room-query-test")));
    assert!(second.next_cursor.is_none());

    // Relay-cursor page resumes by Relay sequence order and skips own rows.
    allow_more_calls(&fixture);
    let relay_first = fixture.query(
        "offline-relay-page",
        json!({ "action": "list", "after": "relay:0", "limit": 2 }),
    );
    let relay_ids: Vec<String> = relay_first.items.iter().map(|i| i.id.clone()).collect();
    assert_eq!(
        relay_ids,
        vec![
            "remote:room-query-test:1".to_owned(),
            "remote:room-query-test:2".to_owned()
        ]
    );
    assert_eq!(relay_first.next_cursor.as_deref(), Some("relay:2"));
    allow_more_calls(&fixture);
    let relay_second = fixture.query(
        "offline-relay-page-2",
        json!({ "action": "list", "after": "relay:2", "limit": 2 }),
    );
    let relay_second_ids: Vec<String> = relay_second.items.iter().map(|i| i.id.clone()).collect();
    assert_eq!(relay_second_ids, vec!["remote:room-query-test:4".to_owned()]);
    assert!(relay_second.next_cursor.is_none());

    // A mirror from another room cannot be read by id either.
    allow_more_calls(&fixture);
    let missing = fixture.query(
        "offline-other-room-get",
        json!({ "action": "get", "ids": ["remote:room-old:2"] }),
    );
    assert!(missing.items.is_empty());
    assert_eq!(missing.missing_ids, vec!["remote:room-old:2".to_owned()]);

    // Historical unbind must stop instead of exposing the cached mirrors.
    allow_more_calls(&fixture);
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "DELETE FROM relay_shared_groups WHERE group_id=?1",
            [&fixture.conversation],
        )
        .unwrap();
    let unbound = fixture.raw_call("unbound-after-launch", json!({ "action": "list" }));
    assert_eq!(unbound["success"], false);
    assert!(unbound["errorMessage"].as_str().unwrap().contains("解除"));
}

#[test]
fn no_relay_binding_never_includes_remote_mirrors() {
    let fixture = host_fixture();
    let local = fixture.add("assistant", "codex", "本机消息");
    fixture.add_with_item(
        "assistant",
        "@bob/codex",
        "remote:room-query-test:3",
        "无绑定时的旧镜像",
    );
    fixture.bind();

    allow_more_calls(&fixture);
    let listed = fixture.query("no-binding-list", json!({ "action": "list", "limit": 30 }));
    let ids: Vec<String> = listed.items.iter().map(|i| i.id.clone()).collect();
    assert_eq!(ids, vec![local]);
    allow_more_calls(&fixture);
    let got = fixture.query(
        "no-binding-get",
        json!({ "action": "get", "ids": ["remote:room-query-test:3"] }),
    );
    assert!(got.items.is_empty());
    assert_eq!(got.missing_ids, vec!["remote:room-query-test:3".to_owned()]);
}

#[test]
fn budget_follows_logical_turn_across_retry_and_rollover_and_validates_generation_and_member() {
    let fixture = host_fixture();
    fixture.add("user", "codex", "公开消息");
    fixture.bind();

    let first = fixture.raw_call("turn-1-a", json!({ "action": "list" }));
    assert_eq!(first["success"], true);
    let second = fixture.raw_call("turn-1-b", json!({ "action": "list" }));
    assert_eq!(second["success"], true);
    let exhausted = fixture.raw_call("turn-1-c", json!({ "action": "list" }));
    assert_eq!(exhausted["success"], false);
    assert!(exhausted["errorMessage"].as_str().unwrap().contains("最多允许"));

    let root_input_id: i64 = fixture
        .store
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM group_task_inputs WHERE task_id=?1 AND message_id='logical-turn-1'",
            [&fixture.task_id],
            |r| r.get(0),
        )
        .unwrap();

    // Retry: a fresh input linked via resume_input_id stays in the same logical turn.
    let retry_thread = format!("thread-retry-{}", uuid::Uuid::new_v4());
    let retry_turn = format!("turn-retry-{}", uuid::Uuid::new_v4());
    {
        let conn = fixture.store.connect().unwrap();
        conn.execute(
            "INSERT INTO group_task_inputs(task_id,message_id,target_agent,model,text,source_agent,status,generation,resume_input_id)
             VALUES(?1,'retry-1','codex','model','query','assistant','queued',0,?2)",
            params![&fixture.task_id, root_input_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE group_task_members SET source_message='retry-1' WHERE task_id=?1 AND agent='codex'",
            [&fixture.task_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE codex_sessions SET thread_id=?1,turn_id=?2,status='running' WHERE conversation_id=?3",
            params![&retry_thread, &retry_turn, &fixture.conversation],
        )
        .unwrap();
    }
    forget_thread_bindings(&fixture.thread);
    register_turn_binding(
        &fixture.store.path,
        &fixture.conversation,
        "codex",
        &retry_thread,
        &retry_turn,
        fixture.current_cutoff(),
    );
    let retry_rejected = raw_call_for(
        &fixture,
        &retry_thread,
        &retry_turn,
        "retry-call",
        json!({ "action": "list" }),
    );
    assert_eq!(retry_rejected["success"], false);
    assert!(retry_rejected["errorMessage"].as_str().unwrap().contains("最多允许"));

    // Context rollover opens a new native thread for the same logical input.
    let rollover_thread = format!("thread-rollover-{}", uuid::Uuid::new_v4());
    let rollover_turn = format!("turn-rollover-{}", uuid::Uuid::new_v4());
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE codex_sessions SET thread_id=?1,turn_id=?2,status='running' WHERE conversation_id=?3",
            params![&rollover_thread, &rollover_turn, &fixture.conversation],
        )
        .unwrap();
    register_turn_binding(
        &fixture.store.path,
        &fixture.conversation,
        "codex",
        &rollover_thread,
        &rollover_turn,
        fixture.current_cutoff(),
    );
    let rollover_params = json!({
        "threadId": rollover_thread,
        "turnId": rollover_turn,
        "callId": "rollover-call",
        "tool": "query_messages",
        "namespace": null,
        "arguments": { "action": "list" },
    });
    let rollover = prepare_tool_call(&fixture.store.path, &rollover_params);
    assert!(rollover.is_err());
    assert!(rollover.unwrap_err().contains("最多允许"));

    // A normal new turn (new input without resume parent) restores the quota.
    let new_thread = format!("thread-new-{}", uuid::Uuid::new_v4());
    let new_turn = format!("turn-new-{}", uuid::Uuid::new_v4());
    {
        let conn = fixture.store.connect().unwrap();
        conn.execute(
            "INSERT INTO group_task_inputs(task_id,message_id,target_agent,model,text,source_agent,status,generation)
             VALUES(?1,'turn-2','codex','model','next','assistant','queued',0)",
            [&fixture.task_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE group_task_members SET source_message='turn-2' WHERE task_id=?1 AND agent='codex'",
            [&fixture.task_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE codex_sessions SET thread_id=?1,turn_id=?2,status='running' WHERE conversation_id=?3",
            params![&new_thread, &new_turn, &fixture.conversation],
        )
        .unwrap();
    }
    register_turn_binding(
        &fixture.store.path,
        &fixture.conversation,
        "codex",
        &new_thread,
        &new_turn,
        fixture.current_cutoff(),
    );
    let fresh_raw = raw_call_for(
        &fixture,
        &new_thread,
        &new_turn,
        "turn-2-call",
        json!({ "action": "list" }),
    );
    assert_eq!(fresh_raw["success"], true, "{}", fresh_raw["errorMessage"]);
    let fresh: MessageQueryResult =
        serde_json::from_str(fresh_raw["contentItems"][0]["text"].as_str().unwrap()).unwrap();
    assert!(!fresh.items.is_empty());

    // Changing the member's source_message invalidates the old binding.
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE group_task_members SET source_message='other-input' WHERE task_id=?1 AND agent='codex'",
            [&fixture.task_id],
        )
        .unwrap();
    let stale_member = raw_call_for(
        &fixture,
        &new_thread,
        &new_turn,
        "stale-member",
        json!({ "action": "list" }),
    );
    assert_eq!(stale_member["success"], false);
    assert!(stale_member["errorMessage"].as_str().unwrap().contains("逻辑轮次"));
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE group_task_members SET source_message='turn-2' WHERE task_id=?1 AND agent='codex'",
            [&fixture.task_id],
        )
        .unwrap();

    // A generation bump invalidates the binding captured for the old generation.
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE group_tasks SET generation=generation+1 WHERE id=?1",
            [&fixture.task_id],
        )
        .unwrap();
    let stale_generation = raw_call_for(
        &fixture,
        &new_thread,
        &new_turn,
        "stale-generation",
        json!({ "action": "list" }),
    );
    assert_eq!(stale_generation["success"], false);
    assert!(stale_generation["errorMessage"].as_str().unwrap().contains("轮次"));
}

#[test]
fn budget_state_stays_bounded_when_many_turns_accumulate() {
    let fixture = host_fixture();
    fixture.add("user", "codex", "公开消息");
    fixture.bind();
    {
        let (lock, _) = call_cache();
        let mut cache = lock.lock().unwrap();
        for index in 0..(MAX_TRACKED_BUDGETS + 16) {
            cache.budgets.insert(
                format!("dummy-task:{}", index % 64),
                BudgetEntry {
                    used: 1,
                    last_used: index as u64,
                },
            );
        }
    }
    allow_more_calls(&fixture);
    let called = fixture.raw_call("bounded-budget", json!({ "action": "list" }));
    assert_eq!(called["success"], true);
    let (lock, _) = call_cache();
    let cache = lock.lock().unwrap();
    assert!(cache.budgets.len() <= MAX_TRACKED_BUDGETS);
    let budget_prefix = format!("{}:codex:", fixture.task_id);
    assert!(cache.budgets.keys().any(|key| key.starts_with(&budget_prefix)));
}

#[test]
fn duplicate_wait_does_not_block_on_cancellation_and_budget_reservation_is_atomic() {
    let fixture = host_fixture();
    fixture.add("user", "codex", "公开消息");
    fixture.bind();

    let params = json!({
        "threadId": fixture.thread,
        "turnId": fixture.turn,
        "callId": "inflight-duplicate",
        "tool": "query_messages",
        "namespace": null,
        "arguments": { "action": "list" },
    });
    let inflight = prepare_tool_call(&fixture.store.path, &params).expect("first call reserves");
    let db_path = fixture.store.path.clone();
    let duplicate_params = params.clone();
    let waiter = std::thread::spawn(move || {
        let started = Instant::now();
        let outcome = prepare_tool_call(&db_path, &duplicate_params);
        (started.elapsed(), outcome)
    });
    std::thread::sleep(Duration::from_millis(150));
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE codex_sessions SET status='cancel_requested' WHERE thread_id=?1",
            [&fixture.thread],
        )
        .unwrap();
    let (elapsed, outcome) = waiter.join().unwrap();
    assert!(outcome.is_err(), "duplicate wait must stop when the turn is cancelled");
    assert!(
        elapsed < Duration::from_secs(2),
        "duplicate wait blocked on cancellation for {elapsed:?}"
    );
    let _ = complete_tool_call(&fixture.store.path, &inflight);
    fixture
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE codex_sessions SET status='running' WHERE thread_id=?1",
            [&fixture.thread],
        )
        .unwrap();
    allow_more_calls(&fixture);

    // Concurrent distinct calls share one atomic budget: only two may reserve.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for index in 0..8 {
        let barrier = barrier.clone();
        let db_path = fixture.store.path.clone();
        let thread = fixture.thread.clone();
        let turn = fixture.turn.clone();
        handles.push(std::thread::spawn(move || {
            let params = json!({
                "threadId": thread,
                "turnId": turn,
                "callId": format!("concurrent-{index}"),
                "tool": "query_messages",
                "namespace": null,
                "arguments": { "action": "list" },
            });
            barrier.wait();
            prepare_tool_call(&db_path, &params)
        }));
    }
    let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let reserved = outcomes.iter().filter(|o| o.is_ok()).count();
    let rejected = outcomes
        .iter()
        .filter(|o| {
            o.as_ref()
                .err()
                .is_some_and(|message| message.contains("最多允许"))
        })
        .count();
    assert_eq!(reserved, MAX_CALLS_PER_TASK_MEMBER as usize);
    assert_eq!(rejected, 8 - MAX_CALLS_PER_TASK_MEMBER as usize);
    allow_more_calls(&fixture);
}

#[test]
fn relay_results_correlate_to_local_messages_via_client_event_id_and_publish_receipt() {
    let fixture = host_fixture();
    let own_a = fixture.add("assistant", "codex", "本机已发布 A");
    let own_b = fixture.add("assistant", "codex", "本机已发布 B");
    fixture.add_with_item(
        "assistant",
        "@bob/codex",
        "remote:room-query-test:1",
        "远端镜像",
    );
    insert_relay_binding(&fixture, "room-query-test", 5, "alice");
    fixture.bind();

    allow_more_calls(&fixture);
    let params = json!({
        "threadId": fixture.thread,
        "turnId": fixture.turn,
        "callId": "corr-binding",
        "tool": "query_messages",
        "namespace": null,
        "arguments": { "action": "list" },
    });
    let binding = prepare_tool_call(&fixture.store.path, &params)
        .expect("binding")
        .binding;
    allow_more_calls(&fixture);
    let future = fixture.add("assistant", "codex", "截止后的本地消息");

    let connection = fixture.store.connect().unwrap();
    let make_item = |id: &str, seq: i64, event: Option<String>| MessageQueryItem {
        source: "relay".into(),
        id: id.to_owned(),
        local_seq: None,
        room_id: Some("room-query-test".into()),
        relay_seq: Some(seq),
        client_event_id: event,
        sender: "@alice/codex".into(),
        created_at: String::new(),
        text: "same message".into(),
        truncated: false,
        next_offset_chars: None,
    };
    let by_client_event = make_item(
        "remote:room-query-test:7",
        7,
        Some(own_a.clone()),
    );
    assert_eq!(
        correlate_relay_item(&connection, &binding, "room-query-test", &by_client_event).unwrap(),
        Some(own_a.clone())
    );

    // Receipt fallback when the server response carries only the Relay sequence.
    crate::relay_client::record_publish_receipt(
        "http://127.0.0.1:1",
        "room-query-test",
        9,
        &own_b,
    );
    let by_receipt = make_item("remote:room-query-test:9", 9, None);
    assert_eq!(
        correlate_relay_item(&connection, &binding, "room-query-test", &by_receipt).unwrap(),
        Some(own_b.clone())
    );

    // Remote ids, messages after the local cutoff, and other rooms never correlate.
    let remote_event = make_item(
        "remote:room-query-test:1",
        1,
        Some("remote:room-query-test:1".into()),
    );
    assert_eq!(
        correlate_relay_item(&connection, &binding, "room-query-test", &remote_event).unwrap(),
        None
    );
    let future_event = make_item("remote:room-query-test:8", 8, Some(future.clone()));
    assert_eq!(
        correlate_relay_item(&connection, &binding, "room-query-test", &future_event).unwrap(),
        None
    );
    let other_room = make_item("remote:room-old:7", 7, Some(own_a.clone()));
    assert_eq!(
        correlate_relay_item(&connection, &binding, "room-old", &other_room).unwrap(),
        None
    );
}

#[test]
fn local_list_and_search_pages_do_not_skip_rows_after_body_budget_exhaustion() {
    let fixture = host_fixture();
    let mut ids = Vec::new();
    for _ in 0..8 {
        ids.push(fixture.add("assistant", "codex", &"中".repeat(500)));
    }
    fixture.bind();

    // 5 × 1500 bytes + 690 clipped bytes leaves 2 bytes; the 7th row has a
    // 3-byte first character and must move to the next page rather than be
    // emitted as an empty body.
    allow_more_calls(&fixture);
    let first = fixture.query("budget-list-1", json!({ "action": "list", "limit": 30 }));
    assert_eq!(first.items.len(), 6);
    assert_eq!(
        first.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        ids[..6].to_vec()
    );
    assert!(first.items[5].truncated);
    assert_eq!(first.items[5].text.len(), 690);
    assert!(first.truncated);
    let seq_of_sixth: i64 = fixture
        .store
        .connect()
        .unwrap()
        .query_row(
            "SELECT sequence FROM codex_messages WHERE conversation_id=?1 AND item_id=?2",
            params![fixture.conversation, ids[5]],
            |r| r.get(0),
        )
        .unwrap();
    let cursor = first.next_cursor.clone().expect("more rows after budget stop");
    assert_eq!(cursor, format!("local:{seq_of_sixth}"));

    allow_more_calls(&fixture);
    let second = fixture.query(
        "budget-list-2",
        json!({ "action": "list", "limit": 30, "after": cursor }),
    );
    assert_eq!(
        second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        ids[6..].to_vec()
    );
    assert!(second.items.iter().all(|i| !i.truncated && i.text.len() == 1500));
    assert!(second.next_cursor.is_none());
    let combined: Vec<String> = first
        .items
        .iter()
        .chain(second.items.iter())
        .map(|i| i.id.clone())
        .collect();
    assert_eq!(combined, ids);

    // Exact zero remaining: five 1500-byte rows plus a 692-byte row fill the
    // whole 8 KiB body budget; the following row must still be returned next.
    let zero_fixture = host_fixture();
    for _ in 0..5 {
        zero_fixture.add("assistant", "codex", &"中".repeat(500));
    }
    zero_fixture.add("assistant", "codex", &"a".repeat(692));
    let tail = zero_fixture.add("assistant", "codex", "预算耗尽后的下一条消息");
    zero_fixture.bind();

    allow_more_calls(&zero_fixture);
    let zero_first = zero_fixture.query("budget-zero-1", json!({ "action": "list", "limit": 30 }));
    assert_eq!(zero_first.items.len(), 6);
    assert_eq!(zero_first.items[5].text.len(), 692);
    assert!(!zero_first.items[5].truncated);
    let cursor = zero_first.next_cursor.clone().expect("exhausted page leaves a cursor");
    assert!(cursor.starts_with("local:"));
    allow_more_calls(&zero_fixture);
    let zero_second = zero_fixture.query(
        "budget-zero-2",
        json!({ "action": "list", "limit": 30, "after": cursor }),
    );
    assert_eq!(
        zero_second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        vec![tail]
    );
    assert_eq!(zero_second.items[0].text, "预算耗尽后的下一条消息");
    assert!(zero_second.next_cursor.is_none());

    // Search pages obey the same rule: 8 full 999-byte multibyte snippets plus
    // one 198-byte remainder leaves 2 bytes, so the 10th hit must not be lost.
    let search_fixture = host_fixture();
    let mut search_ids = Vec::new();
    for _ in 0..10 {
        search_ids.push(search_fixture.add(
            "assistant",
            "codex",
            &format!("定价{}", "长".repeat(400)),
        ));
    }
    search_fixture.bind();

    allow_more_calls(&search_fixture);
    let search_first = search_fixture.query(
        "budget-search-1",
        json!({ "action": "search", "query": "定价", "limit": 30 }),
    );
    assert_eq!(search_first.items.len(), 9);
    assert_eq!(
        search_first.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        search_ids[..9].to_vec()
    );
    assert!(search_first.items[8].truncated);
    assert_eq!(search_first.items[8].text.len(), 198);
    assert!(search_first.items.iter().all(|i| i.text.contains("定价")));
    let cursor = search_first.next_cursor.clone().expect("remaining search hit");
    assert!(cursor.starts_with("local:"));
    allow_more_calls(&search_fixture);
    let search_second = search_fixture.query(
        "budget-search-2",
        json!({ "action": "search", "query": "定价", "limit": 30, "after": cursor }),
    );
    assert_eq!(
        search_second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        vec![search_ids[9].clone()]
    );
    assert!(search_second.items[0].text.contains("定价"));
    assert!(search_second.next_cursor.is_none());
}

#[test]
fn offline_mirror_pages_do_not_skip_rows_after_body_budget_exhaustion() {
    let fixture = host_fixture();
    let mut ids = Vec::new();
    for seq in 1..=8 {
        let id = format!("remote:room-query-test:{seq}");
        fixture.add_with_item("assistant", "@bob/codex", &id, &"中".repeat(500));
        ids.push(id);
    }
    insert_relay_binding(&fixture, "room-query-test", 20, "alice");
    fixture.bind();

    allow_more_calls(&fixture);
    let first = fixture.query(
        "mirror-budget-1",
        json!({ "action": "list", "after": "relay:0", "limit": 30 }),
    );
    assert!(!first.complete);
    assert_eq!(first.items.len(), 6);
    assert_eq!(first.items[5].text.len(), 690);
    assert!(first.items[5].truncated);
    assert_eq!(first.next_cursor.as_deref(), Some("relay:6"));

    allow_more_calls(&fixture);
    let second = fixture.query(
        "mirror-budget-2",
        json!({ "action": "list", "after": "relay:6", "limit": 30 }),
    );
    assert_eq!(
        second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        ids[6..].to_vec()
    );
    assert!(second.items.iter().all(|i| !i.truncated && i.text.len() == 1500));
    assert!(second.next_cursor.is_none());
    let combined: Vec<String> = first
        .items
        .iter()
        .chain(second.items.iter())
        .map(|i| i.id.clone())
        .collect();
    assert_eq!(combined, ids);

    // Mirror search pages also stop before a hit whose snippet cannot fit.
    let search_fixture = host_fixture();
    let mut search_ids = Vec::new();
    for seq in 1..=10 {
        let id = format!("remote:room-query-test:{seq}");
        search_fixture.add_with_item(
            "assistant",
            "@bob/codex",
            &id,
            &format!("定价{}", "长".repeat(400)),
        );
        search_ids.push(id);
    }
    insert_relay_binding(&search_fixture, "room-query-test", 20, "alice");
    search_fixture.bind();

    allow_more_calls(&search_fixture);
    let search_first = search_fixture.query(
        "mirror-search-1",
        json!({ "action": "search", "query": "定价", "after": "relay:0", "limit": 30 }),
    );
    assert_eq!(search_first.items.len(), 9);
    assert_eq!(search_first.items[8].text.len(), 198);
    assert_eq!(search_first.next_cursor.as_deref(), Some("relay:9"));
    allow_more_calls(&search_fixture);
    let search_second = search_fixture.query(
        "mirror-search-2",
        json!({ "action": "search", "query": "定价", "after": "relay:9", "limit": 30 }),
    );
    assert_eq!(
        search_second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        vec![search_ids[9].clone()]
    );
    assert!(search_second.items[0].text.contains("定价"));
    assert!(search_second.next_cursor.is_none());
}

#[test]
fn search_snippets_keep_complete_keyword_when_context_is_long_multibyte() {
    // 8 hits of 1000 bytes leave 192 bytes; the 9th hit is 60 emoji (240 bytes)
    // followed by the keyword. The snippet must show the complete keyword
    // instead of clipping inside the emoji run while still advancing the cursor.
    let fixture = host_fixture();
    let mut ids = Vec::new();
    for _ in 0..8 {
        ids.push(fixture.add(
            "assistant",
            "codex",
            &format!("定价{}", "a".repeat(994)),
        ));
    }
    let emoji_hit = fixture.add("assistant", "codex", &format!("{}定价", "😀".repeat(60)));
    let next_hit = fixture.add("assistant", "codex", "定价续页");
    fixture.bind();

    allow_more_calls(&fixture);
    let first = fixture.query(
        "emoji-search-1",
        json!({ "action": "search", "query": "定价", "limit": 30 }),
    );
    assert_eq!(first.items.len(), 9);
    assert_eq!(
        first.items[..8].iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        ids
    );
    assert_eq!(first.items[8].id, emoji_hit);
    assert!(first.items[8].truncated);
    assert!(first.items[8].text.starts_with('…'));
    assert!(
        first.items[8].text.contains("定价"),
        "snippet dropped keyword: {}",
        first.items[8].text
    );
    assert!(first.items[8].text.len() <= 192);
    assert!(first.truncated);
    let cursor = first.next_cursor.clone().expect("remaining hit");
    assert!(cursor.starts_with("local:"));
    allow_more_calls(&fixture);
    let second = fixture.query(
        "emoji-search-2",
        json!({ "action": "search", "query": "定价", "limit": 30, "after": cursor }),
    );
    assert_eq!(
        second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        vec![next_hit]
    );
    assert!(second.items[0].text.contains("定价"));
    assert!(second.next_cursor.is_none());

    // 8 × 1000 + 184 bytes leave 8 bytes, less than ellipsis + keyword (9
    // bytes): the next hit stays on the following page rather than being sent
    // without its keyword.
    let tight = host_fixture();
    for _ in 0..8 {
        tight.add("assistant", "codex", &format!("定价{}", "a".repeat(994)));
    }
    let full_184 = tight.add("assistant", "codex", &format!("定价{}", "b".repeat(178)));
    let emoji_next = tight.add("assistant", "codex", &format!("{}定价", "😀".repeat(60)));
    tight.bind();

    allow_more_calls(&tight);
    let tight_first = tight.query(
        "tight-search-1",
        json!({ "action": "search", "query": "定价", "limit": 30 }),
    );
    assert_eq!(tight_first.items.len(), 9);
    assert_eq!(tight_first.items[8].id, full_184);
    assert_eq!(tight_first.items[8].text.len(), 184);
    assert!(!tight_first.items[8].truncated);
    assert!(tight_first.items.iter().all(|i| i.text.contains("定价")));
    let tight_cursor = tight_first
        .next_cursor
        .clone()
        .expect("hit deferred for insufficient snippet budget");
    allow_more_calls(&tight);
    let tight_second = tight.query(
        "tight-search-2",
        json!({ "action": "search", "query": "定价", "limit": 30, "after": tight_cursor }),
    );
    assert_eq!(
        tight_second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        vec![emoji_next]
    );
    assert!(tight_second.items[0].text.contains("定价"));
    assert!(tight_second.next_cursor.is_none());

    // Offline mirror search follows the same rule.
    let mirror = host_fixture();
    let mut mirror_ids = Vec::new();
    for seq in 1..=8 {
        let id = format!("remote:room-query-test:{seq}");
        mirror.add_with_item(
            "assistant",
            "@bob/codex",
            &id,
            &format!("定价{}", "a".repeat(994)),
        );
        mirror_ids.push(id);
    }
    let mirror_emoji = format!("remote:room-query-test:9");
    mirror.add_with_item(
        "assistant",
        "@bob/codex",
        &mirror_emoji,
        &format!("{}定价", "😀".repeat(60)),
    );
    let mirror_next = format!("remote:room-query-test:10");
    mirror.add_with_item("assistant", "@bob/codex", &mirror_next, "定价续页");
    insert_relay_binding(&mirror, "room-query-test", 20, "alice");
    mirror.bind();

    allow_more_calls(&mirror);
    let mirror_first = mirror.query(
        "mirror-emoji-search-1",
        json!({ "action": "search", "query": "定价", "after": "relay:0", "limit": 30 }),
    );
    assert_eq!(mirror_first.items.len(), 9);
    assert_eq!(
        mirror_first.items[..8].iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        mirror_ids
    );
    assert_eq!(mirror_first.items[8].id, mirror_emoji);
    assert!(mirror_first.items[8].truncated);
    assert!(
        mirror_first.items[8].text.contains("定价"),
        "mirror snippet dropped keyword: {}",
        mirror_first.items[8].text
    );
    assert!(mirror_first.items[8].text.len() <= 192);
    assert_eq!(mirror_first.next_cursor.as_deref(), Some("relay:9"));
    allow_more_calls(&mirror);
    let mirror_second = mirror.query(
        "mirror-emoji-search-2",
        json!({ "action": "search", "query": "定价", "after": "relay:9", "limit": 30 }),
    );
    assert_eq!(
        mirror_second
            .items
            .iter()
            .map(|i| i.id.clone())
            .collect::<Vec<_>>(),
        vec![mirror_next]
    );
    assert!(mirror_second.items[0].text.contains("定价"));
    assert!(mirror_second.next_cursor.is_none());
}

#[test]
fn local_list_and_search_resume_across_scan_row_boundary_without_skipping() {
    let fixture = host_fixture();
    let scan_rows = crate::message_query::MAX_SCAN_ROWS;
    for index in 0..(scan_rows + 2) {
        fixture.add("assistant", "codex", &format!("非目标消息 {index}"));
    }
    let target = fixture.add("assistant", "deepseek", "目标成员消息：边界命中");
    fixture.bind();

    let boundary_seq: i64 = fixture
        .store
        .connect()
        .unwrap()
        .query_row(
            "SELECT sequence FROM codex_messages WHERE conversation_id=?1 AND role IN ('user','assistant') AND TRIM(text)!='' ORDER BY sequence ASC LIMIT 1 OFFSET ?2",
            params![fixture.conversation, (scan_rows - 1) as i64],
            |r| r.get(0),
        )
        .unwrap();

    allow_more_calls(&fixture);
    let first = fixture.query(
        "scan-member-1",
        json!({ "action": "list", "member": "deepseek" }),
    );
    assert!(first.items.is_empty());
    assert_eq!(
        first.next_cursor.as_deref(),
        Some(format!("local:{boundary_seq}").as_str())
    );
    allow_more_calls(&fixture);
    let second = fixture.query(
        "scan-member-2",
        json!({ "action": "list", "member": "deepseek", "after": first.next_cursor.clone().unwrap() }),
    );
    assert_eq!(
        second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        vec![target.clone()]
    );
    assert!(second.next_cursor.is_none());

    allow_more_calls(&fixture);
    let search_first = fixture.query(
        "scan-search-1",
        json!({ "action": "search", "query": "边界命中" }),
    );
    assert!(search_first.items.is_empty());
    let cursor = search_first.next_cursor.clone().expect("scan bound cursor");
    assert_eq!(cursor, format!("local:{boundary_seq}"));
    allow_more_calls(&fixture);
    let search_second = fixture.query(
        "scan-search-2",
        json!({ "action": "search", "query": "边界命中", "after": cursor }),
    );
    assert_eq!(
        search_second.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
        vec![target]
    );
    assert!(search_second.next_cursor.is_none());
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Minimal one-response-per-request HTTP mock for the Relay message query
/// endpoint. Every response closes the connection so reqwest reconnects.
fn spawn_mock_relay(responses: Vec<Value>) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for response in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        let Some(head_end) = find_header_end(&buf) else {
                            continue;
                        };
                        let header = String::from_utf8_lossy(&buf[..head_end]);
                        let content_len = header
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + content_len {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let body = response.to_string().into_bytes();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), handle)
}

fn mock_relay_item(id: &str, seq: i64, event: Option<&str>, text: &str) -> MessageQueryItem {
    MessageQueryItem {
        source: "relay".into(),
        id: id.to_owned(),
        local_seq: None,
        room_id: Some("room-query-test".into()),
        relay_seq: Some(seq),
        client_event_id: event.map(str::to_owned),
        sender: "@alice/codex".into(),
        created_at: String::new(),
        text: text.to_owned(),
        truncated: false,
        next_offset_chars: None,
    }
}

fn mock_relay_get_result(items: Vec<MessageQueryItem>) -> Value {
    serde_json::to_value(MessageQueryResult {
        source: "relay".into(),
        room_id: Some("room-query-test".into()),
        complete: true,
        truncated: false,
        items,
        next_cursor: None,
        warning: None,
        missing_ids: Vec::new(),
    })
    .unwrap()
}

#[test]
fn relay_bound_get_merges_local_and_remote_aliases_without_false_missing() {
    let fixture = host_fixture();
    let own = fixture.add("assistant", "codex", "本机已发布的原始消息");
    let remote_alias = "remote:room-query-test:7".to_owned();
    let huge_local = fixture.add("assistant", "codex", &"长".repeat(3000));
    let remote_unrelated = "remote:room-query-test:9".to_owned();
    let alias_item = mock_relay_item(&remote_alias, 7, Some(&own), "同一消息的远端副本");
    let unrelated_item = mock_relay_item(
        &remote_unrelated,
        9,
        Some("other-client-event"),
        &"远".repeat(3000),
    );
    // Calls with only local ids make no Relay request; every response below
    // corresponds to one remote `get` call in the order executed.
    let responses = vec![
        mock_relay_get_result(vec![alias_item.clone()]), // forward
        mock_relay_get_result(vec![alias_item.clone()]), // reversed
        mock_relay_get_result(vec![alias_item.clone()]), // duplicate alias
        mock_relay_get_result(vec![alias_item.clone()]), // mixed with missing id
        mock_relay_get_result(vec![unrelated_item]),     // mixed budget
        mock_relay_get_result(vec![alias_item]),         // alias only
    ];
    let (server_url, mock) = spawn_mock_relay(responses);
    insert_relay_binding_for(&fixture, &server_url, "room-query-test", 20, "alice");
    fixture.bind();

    // Local id first, then its Relay alias: one item, no false missing id.
    allow_more_calls(&fixture);
    let forward = fixture.query(
        "get-alias-forward",
        json!({ "action": "get", "ids": [own, remote_alias] }),
    );
    assert!(forward.missing_ids.is_empty(), "{:?}", forward.missing_ids);
    assert_eq!(forward.items.len(), 1);
    assert_eq!(forward.items[0].id, own);
    assert_eq!(forward.items[0].source, "local");
    assert_eq!(forward.items[0].text, "本机已发布的原始消息");

    // Relay alias first, then local id.
    allow_more_calls(&fixture);
    let reversed = fixture.query(
        "get-alias-reversed",
        json!({ "action": "get", "ids": [remote_alias, own] }),
    );
    assert!(reversed.missing_ids.is_empty(), "{:?}", reversed.missing_ids);
    assert_eq!(reversed.items.len(), 1);
    assert_eq!(reversed.items[0].id, own);
    assert_eq!(reversed.items[0].source, "local");

    // Duplicate local ids collapse into one emitted item without a Relay call.
    allow_more_calls(&fixture);
    let dup_local = fixture.query(
        "get-alias-dup-local",
        json!({ "action": "get", "ids": [own, own] }),
    );
    assert!(dup_local.missing_ids.is_empty(), "{:?}", dup_local.missing_ids);
    assert_eq!(dup_local.items.len(), 1);
    assert_eq!(dup_local.items[0].id, own);

    // Duplicate Remote alias ids also collapse into one emitted item.
    allow_more_calls(&fixture);
    let dup_alias = fixture.query(
        "get-alias-dup-remote",
        json!({ "action": "get", "ids": [remote_alias, remote_alias] }),
    );
    assert!(dup_alias.missing_ids.is_empty(), "{:?}", dup_alias.missing_ids);
    assert_eq!(dup_alias.items.len(), 1);
    assert_eq!(dup_alias.items[0].id, own);
    assert_eq!(dup_alias.items[0].source, "local");

    // Mixed local + alias + a genuinely missing id.
    allow_more_calls(&fixture);
    let with_missing = fixture.query(
        "get-alias-missing",
        json!({ "action": "get", "ids": [own, remote_alias, "missing-id"] }),
    );
    assert_eq!(with_missing.items.len(), 1);
    assert_eq!(with_missing.missing_ids, vec!["missing-id".to_owned()]);

    // Shared body budget across sources: the 9000-byte local message consumes
    // the 8 KiB budget, so the relay item is flagged truncated with its resume
    // offset instead of disappearing or being reported missing.
    allow_more_calls(&fixture);
    let mixed_budget = fixture.query(
        "get-alias-budget",
        json!({ "action": "get", "ids": [huge_local, remote_unrelated] }),
    );
    assert!(mixed_budget.missing_ids.is_empty(), "{:?}", mixed_budget.missing_ids);
    assert_eq!(mixed_budget.items.len(), 2);
    assert_eq!(mixed_budget.items[0].id, huge_local);
    assert!(mixed_budget.items[0].truncated);
    assert!(mixed_budget.items[0].next_offset_chars.is_some());
    assert_eq!(mixed_budget.items[1].id, remote_unrelated);
    assert_eq!(mixed_budget.items[1].source, "relay");
    assert!(mixed_budget.items[1].truncated);
    assert_eq!(mixed_budget.items[1].next_offset_chars, Some(0));
    assert!(mixed_budget.items[1].text.len() <= 2);
    assert!(mixed_budget.truncated);

    // Remote id only: the correlated local row is returned with client_event_id.
    allow_more_calls(&fixture);
    let alias_only = fixture.query(
        "get-alias-only",
        json!({ "action": "get", "ids": [remote_alias] }),
    );
    assert!(alias_only.missing_ids.is_empty(), "{:?}", alias_only.missing_ids);
    assert_eq!(alias_only.items.len(), 1);
    assert_eq!(alias_only.items[0].id, own);
    assert_eq!(alias_only.items[0].source, "local");
    assert_eq!(alias_only.items[0].client_event_id.as_deref(), Some(own.as_str()));

    mock.join().unwrap();
}

#[test]
fn relay_bound_get_reports_truncated_for_existing_local_and_relay_items() {
    let fixture = host_fixture();
    let long_local = fixture.add("assistant", "codex", &"长".repeat(3000)); // 9000 bytes
    let short_local = fixture.add("assistant", "codex", "本地短消息");
    let pre_truncated_id = "remote:room-query-test:8".to_owned();
    let mut pre_truncated = mock_relay_item(
        &pre_truncated_id,
        8,
        Some("other-client-event-8"),
        "远端已截断正文",
    );
    pre_truncated.truncated = true;
    pre_truncated.next_offset_chars = Some(120);
    let whole_remote_id = "remote:room-query-test:9".to_owned();
    let whole_remote = mock_relay_item(
        &whole_remote_id,
        9,
        Some("other-client-event-9"),
        "远端完整正文",
    );
    let alias_of_long = "remote:room-query-test:7".to_owned();
    let alias_item = mock_relay_item(&alias_of_long, 7, Some(&long_local), "同一消息的远端副本");
    let responses = vec![
        mock_relay_get_result(vec![pre_truncated.clone()]), // pre-truncated relay only
        mock_relay_get_result(vec![pre_truncated.clone()]), // mixed with short local
        mock_relay_get_result(vec![alias_item]),            // alias of truncated local
        mock_relay_get_result(vec![whole_remote]),          // whole relay item
    ];
    let (server_url, mock) = spawn_mock_relay(responses);
    insert_relay_binding_for(&fixture, &server_url, "room-query-test", 20, "alice");
    fixture.bind();

    // Long local message only: the local slice is truncated and the overall
    // result must say so (no Relay request is made for local ids).
    allow_more_calls(&fixture);
    let long_only = fixture.query(
        "get-trunc-long-local",
        json!({ "action": "get", "ids": [long_local] }),
    );
    assert_eq!(long_only.items.len(), 1);
    assert_eq!(long_only.items[0].source, "local");
    assert!(long_only.items[0].truncated);
    assert!(long_only.items[0].next_offset_chars.is_some());
    assert!(long_only.truncated);

    // Relay item already truncated upstream and needing no second trim.
    allow_more_calls(&fixture);
    let relay_only = fixture.query(
        "get-trunc-relay-only",
        json!({ "action": "get", "ids": [pre_truncated_id] }),
    );
    assert_eq!(relay_only.items.len(), 1);
    assert_eq!(relay_only.items[0].source, "relay");
    assert!(relay_only.items[0].truncated);
    assert_eq!(relay_only.items[0].text, "远端已截断正文");
    assert_eq!(relay_only.items[0].next_offset_chars, Some(120));
    assert!(relay_only.truncated);

    // Mixed short local + pre-truncated relay: the relay item is not trimmed
    // again, yet the overall result must still report truncation.
    allow_more_calls(&fixture);
    let mixed = fixture.query(
        "get-trunc-mixed",
        json!({ "action": "get", "ids": [short_local, pre_truncated_id] }),
    );
    assert_eq!(mixed.items.len(), 2);
    assert!(!mixed.items[0].truncated);
    assert_eq!(mixed.items[1].source, "relay");
    assert!(mixed.items[1].truncated);
    assert_eq!(mixed.items[1].text, "远端已截断正文");
    assert!(mixed.truncated);

    // Alias dedupe: the Relay alias resolves to a long local message whose
    // slice is truncated; the merged local item must keep the truncation flag
    // and mark the overall result truncated.
    allow_more_calls(&fixture);
    let alias_only = fixture.query(
        "get-trunc-alias",
        json!({ "action": "get", "ids": [alias_of_long] }),
    );
    assert!(alias_only.missing_ids.is_empty(), "{:?}", alias_only.missing_ids);
    assert_eq!(alias_only.items.len(), 1);
    assert_eq!(alias_only.items[0].id, long_local);
    assert_eq!(alias_only.items[0].source, "local");
    assert_eq!(alias_only.items[0].client_event_id.as_deref(), Some(long_local.as_str()));
    assert!(alias_only.items[0].truncated);
    assert!(alias_only.items[0].next_offset_chars.is_some());
    assert!(alias_only.truncated);

    // Whole items remain untruncated.
    allow_more_calls(&fixture);
    let whole = fixture.query(
        "get-trunc-whole",
        json!({ "action": "get", "ids": [whole_remote_id] }),
    );
    assert_eq!(whole.items.len(), 1);
    assert_eq!(whole.items[0].source, "relay");
    assert!(!whole.items[0].truncated);
    assert_eq!(whole.items[0].text, "远端完整正文");
    assert!(!whole.truncated);

    mock.join().unwrap();
}
