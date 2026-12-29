import assert from "node:assert/strict";
import { after, test } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";

const server = await createServer({ server: { middlewareMode: true, hmr: false }, appType: "custom" });
after(() => server.close());
const relayApi = await server.ssrLoadModule("/src/features/chats/relayApi.ts");
const { default: PresenceBadge } = await server.ssrLoadModule("/src/features/chats/PresenceBadge.tsx");
const { resolvePeerPresence, resolveLocalPresence, formatPeerOptionLabel } = relayApi;

const peer = (presence) => ({
  address: "@alice/codex",
  handle: "alice",
  user_display_name: "Alice",
  agent_id: "codex",
  agent_display_name: "Alice Codex",
  provider_kind: "codex",
  model_hint: null,
  capabilities: ["discuss"],
  availability: "online",
  presence,
  updated_at: "2026-12-28T00:00:00.000Z",
});

test("room peer presence maps online, offline and missing/legacy states to distinct tones", () => {
  assert.equal(resolvePeerPresence(peer({ status: "online" })).tone, "online");
  assert.equal(resolvePeerPresence(peer({ status: "online" })).label, "在线");
  assert.equal(resolvePeerPresence(peer({ status: "offline" })).tone, "offline");
  assert.equal(resolvePeerPresence(peer({ status: "offline" })).label, "离线");
  // Old server / cache fallback: no presence field must be unknown, never trusting availability=online.
  const legacy = resolvePeerPresence(peer(undefined));
  assert.equal(legacy.tone, "unknown");
  assert.equal(legacy.label, "未知");
  assert.equal(resolvePeerPresence(peer(null)).tone, "unknown");
  assert.equal(resolvePeerPresence(peer({ status: "unexpected" })).tone, "unknown");
});

test("peer option label uses dynamic presence instead of static availability", () => {
  assert.match(formatPeerOptionLabel(peer(undefined)), /（未知 · 讨论）/);
  assert.match(formatPeerOptionLabel(peer({ status: "offline" })), /（离线 · 讨论）/);
});

test("local presence mapping handles online, disabled/abnormal offline and unknown", () => {
  assert.equal(resolveLocalPresence({ agent_id: "codex", status: "online", reason: "运行组件可执行文件可用", checked_at: "" }).tone, "online");
  const offline = resolveLocalPresence({ agent_id: "codex", status: "offline", reason: "已停用", checked_at: "" });
  assert.equal(offline.tone, "offline");
  assert.equal(offline.detail, "已停用");
  // Missing probe result (not yet loaded or request failed) is unknown, not online.
  assert.equal(resolveLocalPresence(undefined).tone, "unknown");
  assert.equal(resolveLocalPresence({ agent_id: "codex", status: "unknown", reason: "等待探测", checked_at: "" }).label, "未知");
});

test("presence badge always renders text alongside the dot state", () => {
  for (const [status, label] of [["online", "在线"], ["offline", "离线"], ["unknown", "未知"]]) {
    const html = renderToStaticMarkup(createElement(PresenceBadge, { presence: resolvePeerPresence(peer({ status })) }));
    assert.match(html, new RegExp(`presence-${status}`));
    assert.match(html, new RegExp(label));
    assert.match(html, /aria-hidden="true"/);
  }
});
