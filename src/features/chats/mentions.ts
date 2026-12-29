import { agentName, agents, providerKind } from "./api";
/** 共享房间的寻址目录；`peers` 可含自己账号挂载的地址。 */
export interface MentionRoom {
  my_handle: string;
  peers: { address: string; handle: string; agent_id: string }[];
}

interface RoomAddress {
  length: number;
  local?: string;
  remote?: string;
  invalid?: string;
}

// `rest` 以 `@` 开头；`@handle/agent` 指向房间时整体识别，规则与后端一致。
function roomAddress(rest: string, targets: MentionTarget[], room?: MentionRoom | null): RoomAddress | null {
  if (!room) return null;
  const match = rest.match(/^@([a-z0-9_-]+)\/([a-z0-9_-]+)(?!\/)/i);
  if (!match) return null;
  const [token, handle, agent] = match;
  const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();
  const own = same(handle, room.my_handle);
  const knownHandle = own || room.peers.some(p => same(p.handle, handle));
  const looksLikeAgent = targets.some(t => same(t.agentId, agent)) || room.peers.some(p => same(p.agent_id, agent));
  if (!knownHandle && !(looksLikeAgent && !targets.some(t => same(t.label, handle)))) return null;
  if (own) {
    const local = targets.find(t => same(t.agentId, agent))?.agentId;
    return { length: token.length, local, invalid: local ? undefined : token.slice(1) };
  }
  const peer = room.peers.find(p => same(p.address, token));
  return { length: token.length, remote: peer?.address, invalid: peer ? undefined : token.toLowerCase() };
}

export interface MentionSegment {
  text: string;
  agentId?: string;
  provider?: string;
}

const BUILTIN_AGENT_IDS = new Set([
  "codex",
  "deepseek",
  "gemini",
  "claude",
  "antigravity",
  "trae",
]);

interface MentionTarget {
  label: string;
  agentId: string;
  provider: string;
}

function mentionTargets(members: string[]): MentionTarget[] {
  const seenIds = new Set<string>();
  const resolved: { id: string; name: string; provider: string; known: boolean }[] = [];
  for (const id of members) {
    if (seenIds.has(id)) continue;
    seenIds.add(id);
    const found = agents.find(a => a.id === id);
    if (found) {
      resolved.push({
        id: found.id,
        name: found.name,
        provider: found.provider_kind,
        known: true,
      });
    } else if (BUILTIN_AGENT_IDS.has(id)) {
      resolved.push({
        id,
        name: agentName(id),
        provider: providerKind(id),
        known: true,
      });
    } else {
      resolved.push({
        id,
        name: id,
        provider: providerKind(id),
        known: false,
      });
    }
  }

  const knownMembers = resolved.filter(entry => entry.known);
  const targets: MentionTarget[] = [];
  for (const entry of resolved) {
    targets.push({ label: entry.id, agentId: entry.id, provider: entry.provider });
    if (!entry.known) continue;
    const uniqueName =
      knownMembers.filter(other => other.name.toLowerCase() === entry.name.toLowerCase()).length === 1;
    if (uniqueName && entry.name.toLowerCase() !== entry.id.toLowerCase()) {
      targets.push({ label: entry.name, agentId: entry.id, provider: entry.provider });
    }
    if (
      entry.provider === "antigravity" &&
      knownMembers.filter(other => other.provider === "antigravity" || other.name === "反重力").length === 1 &&
      !targets.some(t => t.label === "反重力")
    ) {
      targets.push({ label: "反重力", agentId: entry.id, provider: entry.provider });
    }
  }
  return targets;
}

export function activeMention(text: string, cursor: number) {
  // `@` 前有任何文字（中文、英文、数字）都应弹出菜单；仅排除连续的 `@` 和被转义的 `\\@`。
  // 邮箱如 `mail@example` 不会真正弹出：`example` 匹配不到成员时菜单为空，不显示。
  const match = text.slice(0, cursor).match(/(?:^|[^@\\])@([^\s@]*)$/);
  return match ? { start: cursor - match[1].length - 1, query: match[1].toLowerCase() } : null;
}

export function mentionSegments(text: string, members: string[], room?: MentionRoom | null): { segments: MentionSegment[]; matched: string[] } {
  if (!text) return { segments: [], matched: [] };
  const targets = [...mentionTargets(members)].sort((a, b) => b.label.length - a.label.length);
  if (!targets.length && !room) return { segments: [{ text }], matched: [] };

  const segments: MentionSegment[] = [];
  const matched: string[] = [];
  const pushPlain = (chunk: string) => {
    if (!chunk) return;
    const prev = segments.at(-1);
    if (prev && !prev.agentId) prev.text += chunk;
    else segments.push({ text: chunk });
  };

  let fence: { marker: string; length: number } | null = null;
  let inline: number | null = null;
  const lines = text.split("\n");

  for (let lineIndex = 0; lineIndex < lines.length; lineIndex++) {
    const raw = lines[lineIndex];
    const suffix = lineIndex < lines.length - 1 ? "\n" : "";
    const trimmed = raw.trimStart();
    const marker = trimmed.match(/^(`{3,}|~{3,})/);
    if (marker) {
      if (!fence) fence = { marker: marker[0][0], length: marker[0].length };
      else if (fence.marker === marker[0][0] && marker[0].length >= fence.length && !trimmed.slice(marker[0].length).trim()) fence = null;
      pushPlain(raw + suffix);
      continue;
    }
    if (fence || trimmed.startsWith("文本附件：") || trimmed.startsWith(">") || raw.startsWith("    ") || raw.startsWith("\t")) {
      pushPlain(raw + suffix);
      continue;
    }

    let plainStart = 0;
    for (let cursor = 0; cursor < raw.length; cursor++) {
      if (raw[cursor] === "`") {
        const width = raw.slice(cursor).match(/^`+/)![0].length;
        if (inline === width) inline = null;
        else if (inline === null) inline = width;
        cursor += width - 1;
        continue;
      }
      if (inline !== null || raw[cursor] !== "@" || /[a-z0-9_@\\]/i.test(raw[cursor - 1] ?? "")) continue;
      const address = roomAddress(raw.slice(cursor), targets, room);
      if (address) {
        const id = address.remote ?? address.local;
        if (id) {
          if (cursor > plainStart) pushPlain(raw.slice(plainStart, cursor));
          const local = targets.find(t => t.agentId === address.local);
          segments.push({ text: raw.slice(cursor, cursor + address.length), agentId: id, provider: local?.provider ?? "remote" });
          if (!matched.includes(id)) matched.push(id);
          plainStart = cursor + address.length;
        }
        cursor += address.length - 1;
        continue;
      }
      const target = targets.find(t =>
        raw.slice(cursor + 1, cursor + 1 + t.label.length).toLowerCase() === t.label.toLowerCase() &&
        !/[a-z0-9_-]/i.test(raw[cursor + 1 + t.label.length] ?? ""),
      );
      if (!target) continue;
      if (cursor > plainStart) pushPlain(raw.slice(plainStart, cursor));
      const token = raw.slice(cursor, cursor + 1 + target.label.length);
      segments.push({ text: token, agentId: target.agentId, provider: target.provider });
      if (!matched.includes(target.agentId)) matched.push(target.agentId);
      cursor += target.label.length;
      plainStart = cursor + 1;
    }
    if (plainStart < raw.length) pushPlain(raw.slice(plainStart));
    if (suffix) pushPlain(suffix);
  }

  return { segments, matched };
}

export function insertMention(text: string, start: number, end: number, name: string) {
  const from = activeMention(text, start)?.start ?? start;
  const prefix = text.slice(0, from);
  const insertion = `${prefix && !/\s$/.test(prefix) ? " " : ""}@${name} `;
  return { text: prefix + insertion + text.slice(end), cursor: from + insertion.length };
}

/** 一次扫描得到本机点名、远端地址和无法投递的地址。 */
export function scanMentions(text: string, members: string[], room?: MentionRoom | null) {
  const targets = mentionTargets(members);
  const named: string[] = [];
  const remote: string[] = [];
  const invalid: string[] = [];
  let fence: { marker: string; length: number } | null = null;
  let inline: number | null = null;
  const quotes: string[] = [];
  const closingQuotes: Record<string, string> = { "「": "」", "『": "』", "“": "”", "‘": "’", '"': '"', "'": "'" };
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trimStart();
    const marker = line.match(/^(`{3,}|~{3,})/);
    if (marker) {
      if (!fence) fence = { marker: marker[0][0], length: marker[0].length };
      else if (fence.marker === marker[0][0] && marker[0].length >= fence.length && !line.slice(marker[0].length).trim()) fence = null;
      continue;
    }
    if (fence || line.startsWith("文本附件：") || line.startsWith(">") || raw.startsWith("    ") || raw.startsWith("\t")) continue;
    for (let cursor = 0; cursor < line.length; cursor++) {
      if (inline === null) {
        const character = line[cursor];
        if (quotes.at(-1) === character) { quotes.pop(); continue; }
        const closing = closingQuotes[character];
        if (closing && (character !== "'" || !/[a-z0-9]/i.test(line[cursor - 1] ?? ""))) quotes.push(closing);
        if (quotes.length) continue;
      }
      if (line[cursor] === "`") {
        const width = line.slice(cursor).match(/^`+/)![0].length;
        if (inline === width) inline = null;
        else if (inline === null) inline = width;
        cursor += width - 1;
        continue;
      }
      if (inline !== null || line[cursor] !== "@" || /[a-z0-9_@\\]/i.test(line[cursor - 1] ?? "")) continue;
      const address = roomAddress(line.slice(cursor), targets, room);
      if (address) {
        if (address.local && !named.includes(address.local)) named.push(address.local);
        if (address.remote && !remote.includes(address.remote)) remote.push(address.remote);
        if (address.invalid) invalid.push(address.invalid);
        cursor += address.length - 1;
        continue;
      }
      for (const target of targets) {
        const prefix = `@${target.label}`;
        if (
          line.slice(cursor, cursor + prefix.length).toLowerCase() === prefix.toLowerCase() &&
          !/[a-z0-9_-]/i.test(line[cursor + prefix.length] ?? "") &&
          !named.includes(target.agentId)
        ) {
          named.push(target.agentId);
        }
      }
    }
  }
  return { local: named, remote, invalid };
}

/** 本机收件人；消息只点名远端时为空，不触发默认成员。 */
export function messageRecipients(text: string, members: string[], fallback?: string | string[], room?: MentionRoom | null) {
  const { local, remote } = scanMentions(text, members, room);
  if (local.length || remote.length) return local;
  const kept = [fallback ?? []].flat().flatMap(value => value.split(",")).filter(id => members.includes(id));
  if (kept.length) return kept;
  return members.slice(0, 1);
}

// Recipients for replying to a user message: explicit mentions, else everyone it was delivered to.
export function quotedRecipients(message: { text: string; agent?: string; recipients?: string[] }, members: string[], current: string) {
  const stored = (message.recipients?.length ? message.recipients : [message.agent ?? ""]).filter(id => members.includes(id));
  return messageRecipients(message.text, members, stored.length ? stored : current);
}
