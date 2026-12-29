import assert from "node:assert/strict";
import { after, test } from "node:test";
import { createServer } from "vite";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

const server = await createServer({
  configFile: false,
  server: { middlewareMode: true, hmr: false, watch: { ignored: ["**/src-tauri/**"] } },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => server.close());

const {
  modelDisplayName,
  modelLabel,
  modelOptionDetail,
  modelOptionText,
  resolvedModelId,
} = await server.ssrLoadModule("/src/features/chats/modelCatalog.ts");
const { default: ModelConfigPopover } = await server.ssrLoadModule(
  "/src/features/chats/ModelConfigPopover.tsx",
);
const { default: ContextMeter } = await server.ssrLoadModule(
  "/src/features/chats/ContextMeter.tsx",
);

// Shape observed from Claude Code 2.1.357 initialize: models[].value is the CLI alias,
// displayName is the trusted label, and resolvedModel is the concrete model ID.
const claudeModels = [
  {
    model: "default",
    displayName: "Default (recommended)",
    resolvedModel: "claude-opus-5-6",
    isDefault: true,
    supportedReasoningEfforts: [],
    defaultReasoningEffort: null,
  },
  { model: "opus", displayName: "Opus", resolvedModel: "claude-opus-5-6", isDefault: false },
  { model: "fable", displayName: "Fable", resolvedModel: "claude-fable-5-2", isDefault: false },
  { model: "sonnet", displayName: "Sonnet", resolvedModel: "claude-sonnet-5-6", isDefault: false },
  { model: "haiku", displayName: "Haiku", resolvedModel: "claude-haiku-5-5", isDefault: false },
];

const claudeProbe = {
  version: "2.1.357",
  executable: "/usr/local/bin/claude",
  auth: "Claude Code CLI 原厂登录",
  requires_auth: true,
  models: claudeModels,
  sidebar_warning: null,
};

function renderPopover(overrides = {}) {
  return renderToStaticMarkup(
    createElement(ModelConfigPopover, {
      agent: "claude",
      members: ["claude"],
      isGroup: false,
      probe: claudeProbe,
      connecting: false,
      model: "default",
      disabled: false,
      onAgent: () => {},
      onModel: () => {},
      onConnect: () => {},
      ...overrides,
    }),
  );
}

test("default Claude selection displays the concrete resolved model while keeping its alias value", () => {
  const item = claudeModels[0];
  assert.equal(modelLabel(item), "claude-opus-5-6");
  assert.equal(modelOptionDetail(item), "default → claude-opus-5-6");
  assert.equal(
    modelOptionText(item),
    "Default (recommended) (default → claude-opus-5-6) · 推荐",
  );
  assert.equal(item.model, "default");
  assert.equal(item.isDefault, true);
});

test("explicit Claude selections show alias name together with the concrete model ID", () => {
  assert.equal(modelLabel(claudeModels[1]), "Opus · claude-opus-5-6");
  assert.equal(modelOptionDetail(claudeModels[1]), "opus → claude-opus-5-6");
  assert.equal(modelOptionText(claudeModels[1]), "Opus (opus → claude-opus-5-6)");

  const concrete = { model: "claude-fable-5-2", displayName: "Fable", resolvedModel: "claude-fable-5-2", isDefault: false };
  assert.equal(modelLabel(concrete), "Fable");
  assert.equal(modelOptionDetail(concrete), "claude-fable-5-2");
});

test("missing or untrusted resolved models keep the trusted name or selection ID without guessing", () => {
  const fallbackDefault = { model: "default", displayName: "默认", isDefault: true };
  assert.equal(resolvedModelId(fallbackDefault), "");
  assert.equal(modelLabel(fallbackDefault), "默认");
  assert.equal(modelOptionDetail(fallbackDefault), "default");

  const otherProvider = { model: "gpt-5.4", displayName: "GPT-5.4", isDefault: true };
  assert.equal(modelLabel(otherProvider), "GPT-5.4");
  assert.equal(modelOptionDetail(otherProvider), "gpt-5.4");
  assert.equal(modelOptionText(otherProvider), "GPT-5.4 (gpt-5.4) · 推荐");

  const nameless = { model: "plain", displayName: "", isDefault: false };
  assert.equal(modelDisplayName(nameless), "plain");
  assert.equal(modelLabel(nameless), "plain");
  assert.equal(modelOptionDetail(nameless), "");

  const blankResolved = { model: "opus", displayName: "Opus", resolvedModel: "   ", isDefault: false };
  assert.equal(resolvedModelId(blankResolved), "");
  assert.equal(modelLabel(blankResolved), "Opus");

  const nonStringResolved = { model: "opus", displayName: "Opus", resolvedModel: 123, isDefault: false };
  assert.equal(resolvedModelId(nonStringResolved), "");
  assert.equal(modelLabel(nonStringResolved), "Opus");
});

test("renders the current Claude model and option list with resolved model names", () => {
  const html = renderPopover({ model: "default" });
  assert.match(html, /class="model-config-name">claude-opus-5-6</);
  assert.match(html, /default → claude-opus-5-6/);
  assert.match(html, /opus → claude-opus-5-6/);
  assert.match(html, /Opus/);
  assert.match(html, /Sonnet/);

  const explicitHtml = renderPopover({ model: "opus" });
  assert.match(explicitHtml, /class="model-config-name">Opus · claude-opus-5-6</);
});

test("context meter shows the resolved model label instead of the raw default alias", () => {
  const html = renderToStaticMarkup(
    createElement(ContextMeter, {
      agent: "claude",
      members: ["claude"],
      isGroup: false,
      model: "default",
      modelDisplay: "claude-opus-5-6",
      contextUsage: {
        claude: {
          agentId: "claude",
          providerKind: "claude",
          model: "default",
          usedTokens: 0,
          contextWindow: 200000,
          percent: 0,
          inputTokens: 0,
          outputTokens: 0,
          cachedTokens: 0,
          source: "none",
        },
      },
    }),
  );
  assert.match(html, /claude-opus-5-6/);
  assert.doesNotMatch(html, />default</);
});
