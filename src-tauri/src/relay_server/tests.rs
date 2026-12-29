use crate::relay_protocol::{
    AuthResponse, CodePatchPayload, CompleteEnvelopeRequest, CreateRoomRequest, ExposedAgentSpec,
    JoinRoomRequest, LoginRequest, PublishEventRequest, RegisterRequest, RelayEnvelope, RoomEvent,
    RoomRosterResponse, RoomSummary, SendEnvelopeRequest, UpdateRoomAgentsRequest, UserProfile,
    CAP_DISCUSS, CAP_REVIEW, CAP_WRITE_CODE,
};
use crate::relay_server::{build_router, RelayStore};
use axum::{
    http::{Method, StatusCode},
    serve::Listener,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;

struct MemoryListener {
    rx: mpsc::Receiver<DuplexStream>,
}

impl Listener for MemoryListener {
    type Io = DuplexStream;
    type Addr = ();

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(io) => (io, ()),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> tokio::io::Result<Self::Addr> {
        Ok(())
    }
}

struct TestApp {
    tx: mpsc::Sender<DuplexStream>,
    _server: tokio::task::JoinHandle<()>,
}

impl TestApp {
    fn new(store: RelayStore) -> Self {
        let (tx, rx) = mpsc::channel(32);
        let listener = MemoryListener { rx };
        let router = build_router(store);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            tx,
            _server: server,
        }
    }

    async fn request_raw(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> (StatusCode, Vec<u8>) {
        let (mut client, server_io) = tokio::io::duplex(2 * 1024 * 1024);
        self.tx.send(server_io).await.unwrap();

        let payload = body.unwrap_or_default();
        let mut req_head = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
            payload.len()
        );
        if let Some(tok) = token {
            req_head.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if !payload.is_empty() {
            req_head.push_str("Content-Type: application/json\r\n");
        }
        req_head.push_str("\r\n");

        client.write_all(req_head.as_bytes()).await.unwrap();
        if !payload.is_empty() {
            client.write_all(&payload).await.unwrap();
        }
        client.flush().await.unwrap();

        let mut raw_resp = Vec::new();
        client.read_to_end(&mut raw_resp).await.unwrap();
        parse_http_response(&raw_resp)
    }

    async fn send_json<B: Serialize, R: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        payload: &B,
    ) -> R {
        let raw = serde_json::to_vec(payload).unwrap();
        let (status, bytes) = self.request_raw(method, path, token, Some(raw)).await;
        assert!(
            status.is_success(),
            "unexpected status {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn get_json<R: DeserializeOwned>(&self, path: &str, token: Option<&str>) -> R {
        let (status, bytes) = self.request_raw(Method::GET, path, token, None).await;
        assert!(
            status.is_success(),
            "unexpected status {status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }
}

fn parse_http_response(raw: &[u8]) -> (StatusCode, Vec<u8>) {
    let split_at = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("missing HTTP header terminator");
    let head = std::str::from_utf8(&raw[..split_at]).unwrap();
    let body = &raw[split_at + 4..];
    let first_line = head.lines().next().unwrap();
    let code: u16 = first_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let is_chunked = head.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });
    if !is_chunked {
        return (StatusCode::from_u16(code).unwrap(), body.to_vec());
    }
    let mut decoded = Vec::new();
    let mut cursor = body;
    loop {
        let crlf = cursor
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("missing chunk size CRLF");
        let len_hex = std::str::from_utf8(&cursor[..crlf]).unwrap().trim();
        let chunk_len = usize::from_str_radix(len_hex, 16).unwrap();
        cursor = &cursor[crlf + 2..];
        if chunk_len == 0 {
            break;
        }
        decoded.extend_from_slice(&cursor[..chunk_len]);
        cursor = &cursor[chunk_len + 2..];
    }
    (StatusCode::from_u16(code).unwrap(), decoded)
}

#[tokio::test]
async fn auth_multi_room_isolation_and_envelope_capability_smoke_flow() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("relay-smoke.sqlite");
    let store = RelayStore::open(&db_path).unwrap();
    let app = TestApp::new(store);

    // 1. Auth lifecycle: register, wrong password rejection, login, logout, and hashed persistence.
    let alice_pass = "AliceStrongPass#2026";
    let bob_pass = "BobStrongPass#2026";
    let alice_reg: AuthResponse = app
        .send_json(
            Method::POST,
            "/relay/v1/auth/register",
            None,
            &RegisterRequest {
                handle: "alice".into(),
                display_name: "Alice".into(),
                password: alice_pass.into(),
            },
        )
        .await;
    let bob_reg: AuthResponse = app
        .send_json(
            Method::POST,
            "/relay/v1/auth/register",
            None,
            &RegisterRequest {
                handle: "bob".into(),
                display_name: "Bob".into(),
                password: bob_pass.into(),
            },
        )
        .await;

    let wrong_body = serde_json::to_vec(&LoginRequest {
        handle: "alice".into(),
        password: "WrongPassword!".into(),
    })
    .unwrap();
    let (wrong_status, _) = app
        .request_raw(Method::POST, "/relay/v1/auth/login", None, Some(wrong_body))
        .await;
    assert_eq!(wrong_status, StatusCode::UNAUTHORIZED);

    let alice_login: AuthResponse = app
        .send_json(
            Method::POST,
            "/relay/v1/auth/login",
            None,
            &LoginRequest {
                handle: "alice".into(),
                password: alice_pass.into(),
            },
        )
        .await;
    let me: UserProfile = app
        .get_json("/relay/v1/auth/me", Some(&alice_login.auth_token))
        .await;
    assert_eq!(me.handle, "alice");

    let (logout_status, _) = app
        .request_raw(
            Method::POST,
            "/relay/v1/auth/logout",
            Some(&alice_login.auth_token),
            None,
        )
        .await;
    assert_eq!(logout_status, StatusCode::OK);
    let (after_logout_status, _) = app
        .request_raw(
            Method::GET,
            "/relay/v1/auth/me",
            Some(&alice_login.auth_token),
            None,
        )
        .await;
    assert_eq!(after_logout_status, StatusCode::UNAUTHORIZED);

    {
        let raw_conn = rusqlite::Connection::open(&db_path).unwrap();
        let (salt, pw_hash): (String, String) = raw_conn
            .query_row(
                "SELECT password_salt, password_hash FROM relay_users WHERE handle = 'alice'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(salt.len(), 32);
        assert_ne!(pw_hash, alice_pass);
        let plain_tokens: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM relay_sessions WHERE token_hash IN (?1, ?2)",
                [&alice_reg.auth_token, &bob_reg.auth_token],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(plain_tokens, 0);
    }

    // 2. Multi-room tenant isolation: Alice in Alpha & Beta, Bob only in Alpha.
    let alpha: RoomSummary = app
        .send_json(
            Method::POST,
            "/relay/v1/rooms",
            Some(&alice_reg.auth_token),
            &CreateRoomRequest {
                name: "Room Alpha".into(),
                mode: "development".into(),
            },
        )
        .await;
    let beta: RoomSummary = app
        .send_json(
            Method::POST,
            "/relay/v1/rooms",
            Some(&alice_reg.auth_token),
            &CreateRoomRequest {
                name: "Room Beta".into(),
                mode: "brainstorm".into(),
            },
        )
        .await;
    let joined_alpha: RoomSummary = app
        .send_json(
            Method::POST,
            "/relay/v1/rooms/join",
            Some(&bob_reg.auth_token),
            &JoinRoomRequest {
                invite_code: alpha.invite_code.clone(),
            },
        )
        .await;
    assert_eq!(joined_alpha.room_id, alpha.room_id);
    assert_eq!(joined_alpha.member_count, 2);

    for sub in ["roster", "events", "envelopes"] {
        let (st, _) = app
            .request_raw(
                Method::GET,
                &format!("/relay/v1/rooms/{}/{sub}", beta.room_id),
                Some(&bob_reg.auth_token),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }

    let _: Vec<crate::relay_protocol::RoomPeerAgent> = app
        .send_json(
            Method::PUT,
            &format!("/relay/v1/rooms/{}/agents", alpha.room_id),
            Some(&alice_reg.auth_token),
            &UpdateRoomAgentsRequest {
                agents: vec![ExposedAgentSpec {
                    agent_id: "codex".into(),
                    display_name: "Alice Codex".into(),
                    provider_kind: "codex".into(),
                    model_hint: Some("gpt-5".into()),
                    capabilities: vec![CAP_DISCUSS.into(), CAP_WRITE_CODE.into()],
                    availability: "online".into(),
                }],
            },
        )
        .await;
    let _: Vec<crate::relay_protocol::RoomPeerAgent> = app
        .send_json(
            Method::PUT,
            &format!("/relay/v1/rooms/{}/agents", beta.room_id),
            Some(&alice_reg.auth_token),
            &UpdateRoomAgentsRequest {
                agents: vec![ExposedAgentSpec {
                    agent_id: "claude".into(),
                    display_name: "Alice Claude".into(),
                    provider_kind: "claude".into(),
                    model_hint: None,
                    capabilities: vec![CAP_DISCUSS.into()],
                    availability: "online".into(),
                }],
            },
        )
        .await;
    let _: Vec<crate::relay_protocol::RoomPeerAgent> = app
        .send_json(
            Method::PUT,
            &format!("/relay/v1/rooms/{}/agents", alpha.room_id),
            Some(&bob_reg.auth_token),
            &UpdateRoomAgentsRequest {
                agents: vec![ExposedAgentSpec {
                    agent_id: "reviewer".into(),
                    display_name: "Bob Reviewer".into(),
                    provider_kind: "claude".into(),
                    model_hint: None,
                    capabilities: vec![CAP_DISCUSS.into(), CAP_REVIEW.into()],
                    availability: "online".into(),
                }],
            },
        )
        .await;

    let alpha_roster: RoomRosterResponse = app
        .get_json(
            &format!("/relay/v1/rooms/{}/roster", alpha.room_id),
            Some(&bob_reg.auth_token),
        )
        .await;
    let alpha_addrs: Vec<&str> = alpha_roster
        .agents
        .iter()
        .map(|a| a.address.as_str())
        .collect();
    assert_eq!(alpha_addrs, vec!["@alice/codex", "@bob/reviewer"]);

    let beta_roster: RoomRosterResponse = app
        .get_json(
            &format!("/relay/v1/rooms/{}/roster", beta.room_id),
            Some(&alice_reg.auth_token),
        )
        .await;
    assert_eq!(beta_roster.agents.len(), 1);
    assert_eq!(beta_roster.agents[0].address, "@alice/claude");

    let ev: RoomEvent = app
        .send_json(
            Method::POST,
            &format!("/relay/v1/rooms/{}/events", alpha.room_id),
            Some(&alice_reg.auth_token),
            &PublishEventRequest {
                event_type: "shared_doc_upsert".into(),
                client_event_id: Some("doc-1".into()),
                payload: json!({ "slug": "outline", "version": 1 }),
            },
        )
        .await;
    assert_eq!(ev.seq, 1);

    // 3. Capability enforcement, atomic claim, and CodePatchPayload completion.
    let mismatch_raw = serde_json::to_vec(&SendEnvelopeRequest {
        from_agent: Some("codex".into()),
        to_handle: "bob".into(),
        to_agent: "reviewer".into(),
        kind: "task".into(),
        mode: "write".into(),
        title: "Write code on read-only reviewer".into(),
        context_slice: json!({ "goal": "should fail" }),
        reply_to_envelope_id: None,
        patch: None,
    })
    .unwrap();
    let (mismatch_status, _) = app
        .request_raw(
            Method::POST,
            &format!("/relay/v1/rooms/{}/envelopes", alpha.room_id),
            Some(&alice_reg.auth_token),
            Some(mismatch_raw),
        )
        .await;
    assert_eq!(mismatch_status, StatusCode::BAD_REQUEST);

    let sent_env: RelayEnvelope = app
        .send_json(
            Method::POST,
            &format!("/relay/v1/rooms/{}/envelopes", alpha.room_id),
            Some(&bob_reg.auth_token),
            &SendEnvelopeRequest {
                from_agent: Some("reviewer".into()),
                to_handle: "alice".into(),
                to_agent: "codex".into(),
                kind: "task".into(),
                mode: "write".into(),
                title: "Implement tributary patch".into(),
                context_slice: json!({ "outline": "G1-T1" }),
                reply_to_envelope_id: None,
                patch: None,
            },
        )
        .await;
    assert_eq!(sent_env.status, "pending");

    let (claim_status, claim_bytes) = app
        .request_raw(
            Method::POST,
            &format!("/relay/v1/rooms/{}/envelopes/claim", alpha.room_id),
            Some(&alice_reg.auth_token),
            None,
        )
        .await;
    assert_eq!(claim_status, StatusCode::OK);
    let claimed: Vec<RelayEnvelope> = serde_json::from_slice(&claim_bytes).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].status, "claimed");

    let (_, second_bytes) = app
        .request_raw(
            Method::POST,
            &format!("/relay/v1/rooms/{}/envelopes/claim", alpha.room_id),
            Some(&alice_reg.auth_token),
            None,
        )
        .await;
    let second_claim: Vec<RelayEnvelope> = serde_json::from_slice(&second_bytes).unwrap();
    assert!(second_claim.is_empty());

    let patch_payload = CodePatchPayload {
        base_head: "abb9b2122ddb80656968ff5f02ccf12222a15fa2".into(),
        files: vec!["src-tauri/src/relay_server/mod.rs".into()],
        patch_text: "--- a/mod.rs\n+++ b/mod.rs\n@@ -0,0 +1 @@\n+// tributary\n".into(),
    };
    let completed: RelayEnvelope = app
        .send_json(
            Method::POST,
            &format!(
                "/relay/v1/rooms/{}/envelopes/{}/complete",
                alpha.room_id, sent_env.id
            ),
            Some(&alice_reg.auth_token),
            &CompleteEnvelopeRequest {
                status: "completed".into(),
                result_summary: "已完成支流代码修改并附带补丁。".into(),
                patch: Some(patch_payload.clone()),
            },
        )
        .await;
    assert_eq!(completed.status, "completed");
    assert_eq!(completed.patch, Some(patch_payload));
}

#[tokio::test]
async fn envelope_lookup_requires_membership_and_hides_other_rooms() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("relay.sqlite");
    let app = TestApp::new(RelayStore::open(&db_path).unwrap());
    let mut tokens = Vec::new();
    for handle in ["alice", "mallory"] {
        let auth: AuthResponse = app
            .send_json(
                Method::POST,
                "/relay/v1/auth/register",
                None,
                &RegisterRequest {
                    handle: handle.into(),
                    display_name: handle.into(),
                    password: "StrongPass#2026".into(),
                },
            )
            .await;
        tokens.push(auth.auth_token);
    }
    let mut rooms = Vec::new();
    for name in ["Room Alpha", "Room Beta"] {
        let room: RoomSummary = app
            .send_json(
                Method::POST,
                "/relay/v1/rooms",
                Some(&tokens[0]),
                &CreateRoomRequest {
                    name: name.into(),
                    mode: "development".into(),
                },
            )
            .await;
        rooms.push(room.room_id);
    }
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute(
            "INSERT INTO relay_envelopes(
                id, room_id, from_handle, to_handle, to_agent, kind, mode, title,
                context_slice_json, status
             ) VALUES('env-1', ?1, 'alice', 'alice', 'codex', 'task', 'discuss', 't', '{}', 'pending')",
            [&rooms[0]],
        )
        .unwrap();

    let own = format!("/relay/v1/rooms/{}/envelopes/env-1", rooms[0]);
    let found: RelayEnvelope = app.get_json(&own, Some(&tokens[0])).await;
    assert_eq!(found.id, "env-1");

    let (status, _) = app
        .request_raw(Method::GET, &own, Some(&tokens[1]), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    for path in [
        format!("/relay/v1/rooms/{}/envelopes/env-1", rooms[1]),
        format!("/relay/v1/rooms/{}/envelopes/missing", rooms[0]),
    ] {
        let (status, _) = app
            .request_raw(Method::GET, &path, Some(&tokens[0]), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn message_query_endpoint_requires_membership_isolates_rooms_and_only_returns_chat_message() {
    use crate::relay_server::message_query::{
        MessageQueryRequest, MessageQueryResult, RelayMessageQueryRequest,
    };
    async fn post_relay_query(
        app: &TestApp,
        path: &str,
        token: Option<&str>,
        req: &RelayMessageQueryRequest,
    ) -> (StatusCode, Vec<u8>) {
        let body = serde_json::to_vec(req).unwrap();
        app.request_raw(Method::POST, path, token, Some(body)).await
    }

    let dir = tempfile::tempdir().unwrap();
    let store = RelayStore::open(&dir.path().join("relay-query.sqlite")).unwrap();
    let app = TestApp::new(store);

    let alice: AuthResponse = app
        .send_json(
            Method::POST,
            "/relay/v1/auth/register",
            None,
            &RegisterRequest {
                handle: "alice".into(),
                display_name: "Alice".into(),
                password: "AliceStrongPass#2026".into(),
            },
        )
        .await;
    let bob: AuthResponse = app
        .send_json(
            Method::POST,
            "/relay/v1/auth/register",
            None,
            &RegisterRequest {
                handle: "bob".into(),
                display_name: "Bob".into(),
                password: "BobStrongPass#2026".into(),
            },
        )
        .await;
    let carol: AuthResponse = app
        .send_json(
            Method::POST,
            "/relay/v1/auth/register",
            None,
            &RegisterRequest {
                handle: "carol".into(),
                display_name: "Carol".into(),
                password: "CarolStrongPass#2026".into(),
            },
        )
        .await;

    let room: RoomSummary = app
        .send_json(
            Method::POST,
            "/relay/v1/rooms",
            Some(&alice.auth_token),
            &CreateRoomRequest {
                name: "查询房间".into(),
                mode: "collaboration".into(),
            },
        )
        .await;
    let _: RoomSummary = app
        .send_json(
            Method::POST,
            "/relay/v1/rooms/join",
            Some(&bob.auth_token),
            &JoinRoomRequest {
                invite_code: room.invite_code.clone(),
            },
        )
        .await;
    let other_room: RoomSummary = app
        .send_json(
            Method::POST,
            "/relay/v1/rooms",
            Some(&alice.auth_token),
            &CreateRoomRequest {
                name: "其他房间".into(),
                mode: "collaboration".into(),
            },
        )
        .await;

    let events_path = format!("/relay/v1/rooms/{}/events", room.room_id);
    let publish = |event_type: &str, client_event_id: &str, payload: serde_json::Value| PublishEventRequest {
        event_type: event_type.into(),
        client_event_id: Some(client_event_id.into()),
        payload,
    };
    let _: RoomEvent = app
        .send_json(
            Method::POST,
            &events_path,
            Some(&bob.auth_token),
            &publish(
                "chat_message",
                "bob-1",
                json!({ "role": "assistant", "agent": "codex", "text": "短中文定价口径讨论第一条" }),
            ),
        )
        .await;
    let _: RoomEvent = app
        .send_json(
            Method::POST,
            &events_path,
            Some(&alice.auth_token),
            &publish(
                "chat_message",
                "alice-2",
                json!({ "role": "user", "agent": "", "text": "用户提问：定价怎么定" }),
            ),
        )
        .await;
    // Non chat_message event must never appear in query results.
    let _: RoomEvent = app
        .send_json(
            Method::POST,
            &events_path,
            Some(&alice.auth_token),
            &publish(
                "shared_doc_upsert",
                "doc-3",
                json!({ "slug": "outline", "version": 1, "title": "定价 outline" }),
            ),
        )
        .await;
    // A chat_message payload with a private role must be ignored.
    let _: RoomEvent = app
        .send_json(
            Method::POST,
            &events_path,
            Some(&bob.auth_token),
            &publish(
                "chat_message",
                "bob-4",
                json!({ "role": "system", "agent": "codex", "text": "私有回执 定价" }),
            ),
        )
        .await;
    let _: RoomEvent = app
        .send_json(
            Method::POST,
            &events_path,
            Some(&bob.auth_token),
            &publish(
                "chat_message",
                "bob-5",
                json!({ "role": "assistant", "agent": "codex", "text": "与检索无关的第三条" }),
            ),
        )
        .await;
    let _: RoomEvent = app
        .send_json(
            Method::POST,
            &format!("/relay/v1/rooms/{}/events", other_room.room_id),
            Some(&alice.auth_token),
            &publish(
                "chat_message",
                "other-1",
                json!({ "role": "assistant", "agent": "codex", "text": "另一个房间的定价消息" }),
            ),
        )
        .await;

    let query_path = format!("/relay/v1/rooms/{}/messages/query", room.room_id);

    // Non-members and missing auth are rejected on every call.
    let (status, _) = post_relay_query(&app, &query_path, Some(&carol.auth_token),
        &RelayMessageQueryRequest {
            query: MessageQueryRequest::List {
                after: None,
                limit: None,
                member: None,
                since: None,
                until: None,
            },
            before_seq: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let valid_body = serde_json::to_vec(&RelayMessageQueryRequest {
        query: MessageQueryRequest::List {
            after: None,
            limit: None,
            member: None,
            since: None,
            until: None,
        },
        before_seq: None,
    })
    .unwrap();
    let (status, _) = app
        .request_raw(Method::POST, &query_path, None, Some(valid_body))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Unknown fields in the model-facing request are rejected.
    let raw_unknown = br#"{"query":{"action":"list","room_id":"other"}}"#.to_vec();
    let (status, _) = app
        .request_raw(Method::POST, &query_path, Some(&bob.auth_token), Some(raw_unknown))
        .await;
    assert!(!status.is_success());

    // Pagination: default page of 1 with relay cursor continues stably.
    let (status, bytes) = post_relay_query(&app, &query_path, Some(&bob.auth_token),
        &RelayMessageQueryRequest {
            query: MessageQueryRequest::List {
                after: None,
                limit: Some(1),
                member: None,
                since: None,
                until: None,
            },
            before_seq: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first: MessageQueryResult = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(first.source, "relay");
    assert!(first.complete);
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].id, format!("remote:{}:1", room.room_id));
    assert_eq!(first.items[0].sender, "@bob/codex");
    assert_eq!(first.items[0].client_event_id.as_deref(), Some("bob-1"));
    assert_eq!(first.items[0].relay_seq, Some(1));
    assert!(first.items[0].local_seq.is_none());
    let cursor = first.next_cursor.clone().expect("more relay pages");
    assert_eq!(cursor, "relay:1");
    let (status, bytes) = post_relay_query(&app, &query_path, Some(&bob.auth_token),
        &RelayMessageQueryRequest {
            query: MessageQueryRequest::List {
                after: Some(cursor),
                limit: Some(1),
                member: None,
                since: None,
                until: None,
            },
            before_seq: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second: MessageQueryResult = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(second.items.len(), 1);
    // Seq 2 is alice's user message; seq 3 is a non chat_message event.
    assert_eq!(second.items[0].id, format!("remote:{}:2", room.room_id));
    assert_eq!(second.items[0].sender, "@alice");

    // Search returns only chat_message hits from this room, snippets never span events.
    let (status, bytes) = post_relay_query(&app, &query_path, Some(&bob.auth_token),
        &RelayMessageQueryRequest {
            query: MessageQueryRequest::Search {
                query: "定价".into(),
                after: None,
                limit: Some(30),
                member: None,
                since: None,
                until: None,
            },
            before_seq: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let searched: MessageQueryResult = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(searched.items.len(), 2);
    assert!(searched.items.iter().all(|item| item.text.contains("定价")));
    assert!(searched
        .items
        .iter()
        .all(|item| !item.id.ends_with(":3") && !item.id.ends_with(":4")));
    assert!(searched
        .items
        .iter()
        .all(|item| item.text.chars().count() < 80));

    // Get by remote id; other-room or cutoff ids are reported missing.
    let (status, bytes) = post_relay_query(&app, &query_path, Some(&bob.auth_token),
        &RelayMessageQueryRequest {
            query: MessageQueryRequest::Get {
                ids: vec![format!("remote:{}:1", room.room_id), "remote:other:1".into()],
                offset_chars: None,
            },
            before_seq: None,
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let fetched: MessageQueryResult = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(fetched.items.len(), 1);
    assert_eq!(fetched.items[0].id, format!("remote:{}:1", room.room_id));
    assert_eq!(fetched.missing_ids, vec!["remote:other:1".to_string()]);

    // before_seq clamps results to the turn cutoff captured by the host.
    let (status, bytes) = post_relay_query(&app, &query_path, Some(&bob.auth_token),
        &RelayMessageQueryRequest {
            query: MessageQueryRequest::List {
                after: None,
                limit: Some(30),
                member: None,
                since: None,
                until: None,
            },
            before_seq: Some(1),
        },
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let clamped: MessageQueryResult = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(clamped.items.len(), 1);
    assert_eq!(clamped.items[0].relay_seq, Some(1));
}

#[tokio::test]
async fn relay_query_store_pagination_handles_unparseable_batches_and_body_budget() {
    use crate::relay_server::message_query::{
        MessageQueryRequest, MessageQueryResult, RelayMessageQueryRequest,
    };

    fn insert_chat_event(db_path: &std::path::Path, room_id: &str, seq: i64, payload: &str) {
        rusqlite::Connection::open(db_path)
            .unwrap()
            .execute(
                "INSERT INTO relay_events(room_id,seq,event_type,actor_handle,client_event_id,payload_json)
                 VALUES(?1,?2,'chat_message','bob',?3,?4)",
                rusqlite::params![room_id, seq, format!("ce-{seq}"), payload],
            )
            .unwrap();
    }

    fn chat_payload(text: &str) -> String {
        json!({ "role": "assistant", "agent": "codex", "text": text }).to_string()
    }

    async fn post_query(
        app: &TestApp,
        room_id: &str,
        token: &str,
        req: &RelayMessageQueryRequest,
    ) -> MessageQueryResult {
        let body = serde_json::to_vec(req).unwrap();
        let path = format!("/relay/v1/rooms/{room_id}/messages/query");
        let (status, bytes) = app
            .request_raw(Method::POST, &path, Some(token), Some(body))
            .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("relay-query-page.sqlite");
    let store = RelayStore::open(&db_path).unwrap();
    let app = TestApp::new(store.clone());

    let alice: AuthResponse = app
        .send_json(
            Method::POST,
            "/relay/v1/auth/register",
            None,
            &RegisterRequest {
                handle: "alice".into(),
                display_name: "Alice".into(),
                password: "AliceStrongPass#2026".into(),
            },
        )
        .await;
    let create_room = |name: &'static str| {
        let app = &app;
        let token = alice.auth_token.clone();
        async move {
            let room: RoomSummary = app
                .send_json(
                    Method::POST,
                    "/relay/v1/rooms",
                    Some(&token),
                    &CreateRoomRequest {
                        name: name.into(),
                        mode: "collaboration".into(),
                    },
                )
                .await;
            room
        }
    };

    let list_req = |after: Option<String>, limit: usize| RelayMessageQueryRequest {
        query: MessageQueryRequest::List {
            after,
            limit: Some(limit),
            member: None,
            since: None,
            until: None,
        },
        before_seq: None,
    };

    // Room A: a full batch of unparseable events must advance the cursor and
    // stop being scanned at MAX_SCAN_ROWS instead of looping forever.
    let room_a = create_room("未解析批次").await;
    for seq in 1..=405 {
        insert_chat_event(
            &db_path,
            &room_a.room_id,
            seq,
            r#"{"role":"system","agent":"codex","text":"ignored"}"#,
        );
    }
    insert_chat_event(&db_path, &room_a.room_id, 406, &chat_payload("最后一条可见"));
    let first = post_query(&app, &room_a.room_id, &alice.auth_token, &list_req(None, 30)).await;
    assert!(first.items.is_empty());
    assert_eq!(first.next_cursor.as_deref(), Some("relay:400"));
    let second = post_query(
        &app,
        &room_a.room_id,
        &alice.auth_token,
        &list_req(Some("relay:400".into()), 30),
    )
    .await;
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].relay_seq, Some(406));
    assert_eq!(second.items[0].text, "最后一条可见");
    assert!(second.next_cursor.is_none());

    // Room B: with limit 1 (fetch 2) the very first batch is entirely
    // unparseable; the scan must still reach the valid event at seq 3.
    let room_b = create_room("整批未解析").await;
    for seq in 1..=2 {
        insert_chat_event(&db_path, &room_b.room_id, seq, "not-even-json");
    }
    insert_chat_event(&db_path, &room_b.room_id, 3, &chat_payload("整批跳过后的消息"));
    let small = post_query(&app, &room_b.room_id, &alice.auth_token, &list_req(None, 1)).await;
    assert_eq!(small.items.len(), 1);
    assert_eq!(small.items[0].relay_seq, Some(3));
    assert_eq!(small.items[0].text, "整批跳过后的消息");
    // Page-size stop always hands out a cursor; following it yields no repeat.
    if let Some(cursor) = small.next_cursor.clone() {
        let exhausted = post_query(
            &app,
            &room_b.room_id,
            &alice.auth_token,
            &list_req(Some(cursor), 1),
        )
        .await;
        assert!(exhausted.items.is_empty());
        assert!(exhausted.next_cursor.is_none());
    }

    // Room C: five 1500-byte multibyte messages plus a 690-byte message leave
    // 2 bytes; the 7th row (3-byte first char) must be deferred, not skipped.
    let room_c = create_room("预算边界").await;
    for seq in 1..=5 {
        insert_chat_event(&db_path, &room_c.room_id, seq, &chat_payload(&"中".repeat(500)));
    }
    insert_chat_event(&db_path, &room_c.room_id, 6, &chat_payload(&"a".repeat(690)));
    insert_chat_event(&db_path, &room_c.room_id, 7, &chat_payload("中文下一条"));
    insert_chat_event(&db_path, &room_c.room_id, 8, &chat_payload("中文再下一条"));
    let page_one = post_query(&app, &room_c.room_id, &alice.auth_token, &list_req(None, 30)).await;
    assert_eq!(page_one.items.len(), 6);
    assert_eq!(page_one.items[5].text.len(), 690);
    assert!(!page_one.items[5].truncated);
    assert_eq!(page_one.next_cursor.as_deref(), Some("relay:6"));
    let page_two = post_query(
        &app,
        &room_c.room_id,
        &alice.auth_token,
        &list_req(Some("relay:6".into()), 30),
    )
    .await;
    let page_two_seqs: Vec<Option<i64>> = page_two.items.iter().map(|i| i.relay_seq).collect();
    assert_eq!(page_two_seqs, vec![Some(7), Some(8)]);
    assert_eq!(page_two.items[0].text, "中文下一条");
    assert_eq!(page_two.items[1].text, "中文再下一条");
    assert!(page_two.next_cursor.is_none());

    // Room D: exact zero remaining budget after a full 8 KiB page.
    let room_d = create_room("预算耗尽").await;
    for seq in 1..=5 {
        insert_chat_event(&db_path, &room_d.room_id, seq, &chat_payload(&"中".repeat(500)));
    }
    insert_chat_event(&db_path, &room_d.room_id, 6, &chat_payload(&"a".repeat(692)));
    insert_chat_event(&db_path, &room_d.room_id, 7, &chat_payload("预算耗尽后的下一条"));
    let zero_first = post_query(&app, &room_d.room_id, &alice.auth_token, &list_req(None, 30)).await;
    assert_eq!(zero_first.items.len(), 6);
    assert_eq!(zero_first.items[5].text.len(), 692);
    assert_eq!(zero_first.next_cursor.as_deref(), Some("relay:6"));
    let zero_second = post_query(
        &app,
        &room_d.room_id,
        &alice.auth_token,
        &list_req(Some("relay:6".into()), 30),
    )
    .await;
    assert_eq!(zero_second.items.len(), 1);
    assert_eq!(zero_second.items[0].relay_seq, Some(7));
    assert_eq!(zero_second.items[0].text, "预算耗尽后的下一条");
    assert!(zero_second.next_cursor.is_none());

    // Room E: search snippets with the same budget rule.
    let room_e = create_room("搜索预算").await;
    for seq in 1..=10 {
        insert_chat_event(
            &db_path,
            &room_e.room_id,
            seq,
            &chat_payload(&format!("定价{}", "长".repeat(400))),
        );
    }
    let search_req = |after: Option<String>| RelayMessageQueryRequest {
        query: MessageQueryRequest::Search {
            query: "定价".into(),
            after,
            limit: Some(30),
            member: None,
            since: None,
            until: None,
        },
        before_seq: None,
    };
    let search_first = post_query(&app, &room_e.room_id, &alice.auth_token, &search_req(None)).await;
    assert_eq!(search_first.items.len(), 9);
    assert_eq!(search_first.items[8].text.len(), 198);
    assert_eq!(search_first.next_cursor.as_deref(), Some("relay:9"));
    let search_second = post_query(
        &app,
        &room_e.room_id,
        &alice.auth_token,
        &search_req(Some("relay:9".into())),
    )
    .await;
    assert_eq!(search_second.items.len(), 1);
    assert_eq!(search_second.items[0].relay_seq, Some(10));
    assert!(search_second.items[0].text.contains("定价"));
    assert!(search_second.next_cursor.is_none());

    // Room F: 8 full 1000-byte hits leave 192 bytes; the 9th hit has 60 emoji
    // (240 bytes) before the keyword. The snippet must keep the complete
    // keyword, and a 10th hit needing more than the remaining 3 bytes is
    // deferred to the next page instead of losing its keyword.
    let room_f = create_room("搜索长前文").await;
    for seq in 1..=8 {
        insert_chat_event(
            &db_path,
            &room_f.room_id,
            seq,
            &chat_payload(&format!("定价{}", "a".repeat(994))),
        );
    }
    insert_chat_event(
        &db_path,
        &room_f.room_id,
        9,
        &chat_payload(&format!("{}定价", "😀".repeat(60))),
    );
    insert_chat_event(&db_path, &room_f.room_id, 10, &chat_payload("定价续页"));
    let emoji_first = post_query(&app, &room_f.room_id, &alice.auth_token, &search_req(None)).await;
    assert_eq!(emoji_first.items.len(), 9);
    assert_eq!(emoji_first.items[8].relay_seq, Some(9));
    assert!(emoji_first.items[8].truncated);
    assert!(emoji_first.items[8].text.starts_with('…'));
    assert!(
        emoji_first.items[8].text.contains("定价"),
        "{}",
        emoji_first.items[8].text
    );
    assert!(emoji_first.items[8].text.len() <= 192);
    assert_eq!(emoji_first.next_cursor.as_deref(), Some("relay:9"));
    let emoji_second = post_query(
        &app,
        &room_f.room_id,
        &alice.auth_token,
        &search_req(Some("relay:9".into())),
    )
    .await;
    assert_eq!(emoji_second.items.len(), 1);
    assert_eq!(emoji_second.items[0].relay_seq, Some(10));
    assert!(emoji_second.items[0].text.contains("定价"));
    assert!(emoji_second.next_cursor.is_none());

    // Room G: 8 × 1000 + 184 bytes leave 8 bytes, less than ellipsis + keyword
    // (9 bytes), so the emoji hit stays on page two.
    let room_g = create_room("搜索预算不足命中").await;
    for seq in 1..=8 {
        insert_chat_event(
            &db_path,
            &room_g.room_id,
            seq,
            &chat_payload(&format!("定价{}", "a".repeat(994))),
        );
    }
    insert_chat_event(
        &db_path,
        &room_g.room_id,
        9,
        &chat_payload(&format!("定价{}", "b".repeat(178))),
    );
    insert_chat_event(
        &db_path,
        &room_g.room_id,
        10,
        &chat_payload(&format!("{}定价", "😀".repeat(60))),
    );
    let tight_first = post_query(&app, &room_g.room_id, &alice.auth_token, &search_req(None)).await;
    assert_eq!(tight_first.items.len(), 9);
    assert_eq!(tight_first.items[8].relay_seq, Some(9));
    assert!(!tight_first.items[8].truncated);
    assert_eq!(tight_first.items[8].text.len(), 184);
    assert_eq!(tight_first.next_cursor.as_deref(), Some("relay:9"));
    let tight_second = post_query(
        &app,
        &room_g.room_id,
        &alice.auth_token,
        &search_req(Some("relay:9".into())),
    )
    .await;
    assert_eq!(tight_second.items.len(), 1);
    assert_eq!(tight_second.items[0].relay_seq, Some(10));
    assert!(tight_second.items[0].text.contains("定价"));
    assert!(tight_second.next_cursor.is_none());
}

#[tokio::test]
async fn presence_reports_are_scoped_to_member_mounted_agents_and_expire_by_server_clock() {
    use crate::relay_protocol::{RoomPeerAgent, RoomPresenceAck, RoomPresenceRequest, RoomPresenceReportItem, RoomRosterResponse};

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("relay-presence.sqlite");
    let app = TestApp::new(RelayStore::open(&db_path).unwrap());

    let mut tokens = Vec::new();
    for handle in ["alice", "bob", "mallory"] {
        let auth: AuthResponse = app
            .send_json(
                Method::POST,
                "/relay/v1/auth/register",
                None,
                &RegisterRequest {
                    handle: handle.into(),
                    display_name: handle.into(),
                    password: "StrongPass#2026".into(),
                },
            )
            .await;
        tokens.push(auth.auth_token);
    }
    let (alice_token, bob_token, mallory_token) = (&tokens[0], &tokens[1], &tokens[2]);

    let room: RoomSummary = app
        .send_json(
            Method::POST,
            "/relay/v1/rooms",
            Some(alice_token),
            &CreateRoomRequest { name: "Presence Room".into(), mode: "collaboration".into() },
        )
        .await;
    let join: JoinRoomRequest = JoinRoomRequest { invite_code: room.invite_code.clone() };
    let _: RoomSummary = app
        .send_json(Method::POST, "/relay/v1/rooms/join", Some(bob_token), &join)
        .await;

    // Both members mount one agent; legacy availability defaults to "online" until a heartbeat exists.
    for (token, agent_id, display) in [
        (alice_token, "codex", "Alice Codex"),
        (bob_token, "claude", "Bob Claude"),
    ] {
        let _: Vec<RoomPeerAgent> = app
            .send_json(
                Method::PUT,
                &format!("/relay/v1/rooms/{}/agents", room.room_id),
                Some(token),
                &UpdateRoomAgentsRequest {
                    agents: vec![ExposedAgentSpec {
                        agent_id: agent_id.into(),
                        display_name: display.into(),
                        provider_kind: agent_id.into(),
                        model_hint: None,
                        capabilities: vec![CAP_DISCUSS.into()],
                        availability: "online".into(),
                    }],
                },
            )
            .await;
    }

    // Before any report: availability says online, but dynamic presence is absent (unknown), never faked online.
    let roster: RoomRosterResponse = app
        .get_json(&format!("/relay/v1/rooms/{}/roster", room.room_id), Some(alice_token))
        .await;
    let alice_peer = roster.agents.iter().find(|a| a.handle == "alice").unwrap();
    assert_eq!(alice_peer.availability, "online");
    assert!(alice_peer.presence.is_none());

    // Alice reports online for mounted agent and offline for an unmounted agent.
    let ack: RoomPresenceAck = app
        .send_json(
            Method::POST,
            &format!("/relay/v1/rooms/{}/presence", room.room_id),
            Some(alice_token),
            &RoomPresenceRequest {
                agents: vec![
                    RoomPresenceReportItem { agent_id: "codex".into(), status: "online".into() },
                    RoomPresenceReportItem { agent_id: "not-mounted".into(), status: "offline".into() },
                ],
            },
        )
        .await;
    assert_eq!(ack.accepted_agents, vec!["codex".to_string()]);

    // Non-member cannot report, and invalid status is rejected.
    let (status, _) = app
        .request_raw(
            Method::POST,
            &format!("/relay/v1/rooms/{}/presence", room.room_id),
            Some(mallory_token),
            Some(serde_json::to_vec(&RoomPresenceRequest {
                agents: vec![RoomPresenceReportItem { agent_id: "codex".into(), status: "online".into() }],
            }).unwrap()),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = app
        .request_raw(
            Method::POST,
            &format!("/relay/v1/rooms/{}/presence", room.room_id),
            Some(alice_token),
            Some(serde_json::to_vec(&RoomPresenceRequest {
                agents: vec![RoomPresenceReportItem { agent_id: "codex".into(), status: "busy".into() }],
            }).unwrap()),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Bob sees Alice online; Bob's own agent has never reported and stays unknown.
    let roster: RoomRosterResponse = app
        .get_json(&format!("/relay/v1/rooms/{}/roster", room.room_id), Some(bob_token))
        .await;
    let alice_peer = roster.agents.iter().find(|a| a.handle == "alice").unwrap();
    assert_eq!(alice_peer.presence.as_ref().unwrap().status, "online");
    assert!(alice_peer.presence.as_ref().unwrap().last_seen_at.is_some());
    let bob_peer = roster.agents.iter().find(|a| a.handle == "bob").unwrap();
    assert!(bob_peer.presence.is_none());

    // Server clock: a report older than the timeout resolves to offline without any client action.
    let stale = crate::relay_protocol::PRESENCE_TIMEOUT_SECS + 5;
    let ts = rusqlite::Connection::open(&db_path)
        .unwrap()
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)",
            [format!("-{stale} seconds")],
            |r| r.get::<_, String>(0),
        )
        .unwrap();
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute(
            "UPDATE relay_room_agents SET presence_last_seen_at = ?1 WHERE room_id = ?2 AND user_id = (SELECT user_id FROM relay_users WHERE handle='alice')",
            rusqlite::params![&ts, &room.room_id],
        )
        .unwrap();
    let roster: RoomRosterResponse = app
        .get_json(&format!("/relay/v1/rooms/{}/roster", room.room_id), Some(bob_token))
        .await;
    let alice_peer = roster.agents.iter().find(|a| a.handle == "alice").unwrap();
    assert_eq!(alice_peer.presence.as_ref().unwrap().status, "offline");

    // Recovery: a fresh online report restores online.
    let _: RoomPresenceAck = app
        .send_json(
            Method::POST,
            &format!("/relay/v1/rooms/{}/presence", room.room_id),
            Some(alice_token),
            &RoomPresenceRequest {
                agents: vec![RoomPresenceReportItem { agent_id: "codex".into(), status: "online".into() }],
            },
        )
        .await;
    let roster: RoomRosterResponse = app
        .get_json(&format!("/relay/v1/rooms/{}/roster", room.room_id), Some(bob_token))
        .await;
    let alice_peer = roster.agents.iter().find(|a| a.handle == "alice").unwrap();
    assert_eq!(alice_peer.presence.as_ref().unwrap().status, "online");

    // Explicit offline report is visible immediately.
    let _: RoomPresenceAck = app
        .send_json(
            Method::POST,
            &format!("/relay/v1/rooms/{}/presence", room.room_id),
            Some(alice_token),
            &RoomPresenceRequest {
                agents: vec![RoomPresenceReportItem { agent_id: "codex".into(), status: "offline".into() }],
            },
        )
        .await;
    let roster: RoomRosterResponse = app
        .get_json(&format!("/relay/v1/rooms/{}/roster", room.room_id), Some(bob_token))
        .await;
    let alice_peer = roster.agents.iter().find(|a| a.handle == "alice").unwrap();
    assert_eq!(alice_peer.presence.as_ref().unwrap().status, "offline");

    // Remounting agents must not reuse a previous online state.
    let _: RoomPresenceAck = app
        .send_json(
            Method::POST,
            &format!("/relay/v1/rooms/{}/presence", room.room_id),
            Some(alice_token),
            &RoomPresenceRequest {
                agents: vec![RoomPresenceReportItem { agent_id: "codex".into(), status: "online".into() }],
            },
        )
        .await;
    let _: Vec<RoomPeerAgent> = app
        .send_json(
            Method::PUT,
            &format!("/relay/v1/rooms/{}/agents", room.room_id),
            Some(alice_token),
            &UpdateRoomAgentsRequest {
                agents: vec![ExposedAgentSpec {
                    agent_id: "codex".into(),
                    display_name: "Alice Codex".into(),
                    provider_kind: "codex".into(),
                    model_hint: None,
                    capabilities: vec![CAP_DISCUSS.into()],
                    availability: "online".into(),
                }],
            },
        )
        .await;
    let roster: RoomRosterResponse = app
        .get_json(&format!("/relay/v1/rooms/{}/roster", room.room_id), Some(bob_token))
        .await;
    let alice_peer = roster.agents.iter().find(|a| a.handle == "alice").unwrap();
    assert!(alice_peer.presence.is_none());
}
