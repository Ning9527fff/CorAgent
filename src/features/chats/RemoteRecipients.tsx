import { resolvePeerPresence, type RoomPeerAgent } from "./relayApi";

export type RemoteMode = "read_only" | "discuss" | "write";

const MODE_LABELS: Record<RemoteMode, string> = { read_only: "只读", discuss: "讨论", write: "修改代码" };

function allowedModes(peer: RoomPeerAgent): RemoteMode[] {
  const readable = peer.capabilities.some(cap => cap === "read_code" || cap === "discuss");
  const modes: RemoteMode[] = readable ? ["read_only", "discuss"] : [];
  if (peer.capabilities.includes("write_code")) modes.push("write");
  return modes;
}

/** 未手动选择时只取只读或讨论，从不默认写入。 */
export function defaultRemoteMode(peer: RoomPeerAgent): RemoteMode | undefined {
  if (peer.capabilities.includes("read_code")) return "read_only";
  return peer.capabilities.includes("discuss") ? "discuss" : undefined;
}

/** 输入框中远端收件人的归属和执行模式。 */
export default function RemoteRecipients({ addresses, peers, choices, onChoose }: {
  addresses: string[];
  peers: RoomPeerAgent[];
  choices: Record<string, RemoteMode>;
  onChoose: (address: string, mode: RemoteMode) => void;
}) {
  return <div className="composer-wiki-chips" aria-label="跨端收件人">
    {addresses.map(address => {
      const peer = peers.find(item => item.address === address);
      if (!peer) return null;
      const presence = resolvePeerPresence(peer);
      return <label key={address} title={`${presence.label}：${presence.detail}`}>
        发给 {peer.user_display_name || peer.handle} 的 {peer.agent_display_name}
        <span className={`presence-badge presence-${presence.tone}`}>{presence.label}</span>
        <select value={choices[address] ?? defaultRemoteMode(peer) ?? ""} onChange={event => onChoose(address, event.target.value as RemoteMode)}>
          {!defaultRemoteMode(peer) && <option value="" disabled>请选择模式</option>}
          {allowedModes(peer).map(mode => <option key={mode} value={mode}>{MODE_LABELS[mode]}</option>)}
        </select>
      </label>;
    })}
  </div>;
}
