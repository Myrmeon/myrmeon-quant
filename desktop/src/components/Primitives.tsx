type Tone = "ok" | "warn" | "neutral";

export function StatusBadge({ tone, children }: { tone: Tone; children: React.ReactNode }) {
  return <span className={`badge badge-${tone}`}>{children}</span>;
}

export function Metric({ label, value }: { label: string; value: React.ReactNode }) {
  return (
    <div className="metric">
      <span className="metric-label">{label}</span>
      <strong className="metric-value">{value}</strong>
    </div>
  );
}

export function EmptyState({ children, code }: { children: React.ReactNode; code?: string | null }) {
  return (
    <div className="empty" role="status">
      <p>{children}</p>
      {code ? <code>{code}</code> : null}
    </div>
  );
}
