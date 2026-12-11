import { useQuery } from "@tanstack/react-query";
import { researchStrategies, type StrategyRow } from "../api";
import { t, utc, type Language } from "../i18n";

export function StrategiesPage({ language }: { language: Language }) {
  const strategies = useQuery({ queryKey: ["strategies"], queryFn: researchStrategies, retry: false });
  const rows = strategies.data?.strategies ?? [];
  return (
    <section className="page">
      <div className="page-head">
        <h1>{t(language, "strategies")}</h1>
        <button className="ghost" onClick={() => strategies.refetch()}>
          {t(language, "refresh")}
        </button>
      </div>
      <p className="muted small">{t(language, "noSecrets")}</p>
      {strategies.isPending ? <p role="status" className="muted">{t(language, "loading")}</p> : null}
      {strategies.error ? <p className="error">{String(strategies.error)}</p> : null}
      {strategies.data && rows.length === 0 ? <p className="muted">{t(language, "noStrategies")}</p> : null}
      {rows.length > 0 ? (
        <div className="table-wrap">
          <table>
            <caption className="visually-hidden">{t(language, "strategies")}</caption>
            <thead>
              <tr>
                <th scope="col">strategy</th>
                <th scope="col">{t(language, "version")}</th>
                <th scope="col">{t(language, "manifest")}</th>
                <th scope="col">creator</th>
                <th scope="col">created (UTC)</th>
              </tr>
            </thead>
            <tbody>
              {rows.map((row: StrategyRow) => (
                <tr key={`${row.strategy_id}-${row.strategy_version}`}>
                  <td>{row.strategy_id ?? "—"}</td>
                  <td>{row.strategy_version ?? "—"}</td>
                  <td className="mono">{String(row.manifest_digest ?? "").slice(0, 16)}…</td>
                  <td>{row.creator ?? "—"}</td>
                  <td>{utc(row.created_at_ns)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}
    </section>
  );
}
