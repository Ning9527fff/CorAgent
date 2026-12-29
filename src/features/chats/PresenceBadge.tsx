import type { PresenceView } from "./relayApi";

/// Status dot plus text label. Color alone is never the only indicator.
export default function PresenceBadge({ presence, title }: { presence: PresenceView; title?: string }) {
  return (
    <span
      className={`presence-badge presence-${presence.tone}`}
      title={title ?? presence.detail}
      aria-label={`${presence.label}：${title ?? presence.detail}`}
    >
      <span className="presence-badge-dot" aria-hidden="true" />
      {presence.label}
    </span>
  );
}
