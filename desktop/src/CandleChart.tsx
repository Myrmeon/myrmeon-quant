import { memo, useMemo, useState } from "react";
import type { CandleSeries } from "./api";
import { t, type Language } from "./i18n";

type Props = {
  language: Language;
  series: CandleSeries | null;
  intervalMs: number;
  quality: { status: string; issues?: string[] } | null;
  emptyReason?: string | null;
};

const WIDTH = 980;
const HEIGHT = 380;
const PAD = { left: 8, right: 74, top: 14, bottom: 34 };

function CandleChartImpl({ language, series, intervalMs, quality, emptyReason }: Props) {
  const [hover, setHover] = useState<number | null>(null);
  const geometry = useMemo(() => {
    if (!series || series.candles.length === 0) return null;
    const bars = series.candles;
    let low = Infinity;
    let high = -Infinity;
    let volumeMax = 0;
    for (const bar of bars) {
      low = Math.min(low, Number(bar.low));
      high = Math.max(high, Number(bar.high));
      volumeMax = Math.max(volumeMax, Number(bar.volume ?? 0));
    }
    const pad = (high - low || Math.abs(low) / 100 || 1) * 0.08;
    const innerWidth = WIDTH - PAD.left - PAD.right;
    const plotBottom = HEIGHT - PAD.bottom - (volumeMax > 0 ? 46 : 0);
    const step = innerWidth / bars.length;
    const x = (index: number) => PAD.left + step * (index + 0.5);
    const y = (price: number) => plotBottom - ((price - (low - pad)) / (high + pad - (low - pad))) * (plotBottom - PAD.top);
    return { bars, low: low - pad, high: high + pad, step, x, y, plotBottom, volumeMax };
  }, [series]);

  if (!series || !geometry) {
    return (
      <div className="chart-empty" role="status">
        <p>{t(language, "emptyChart")}</p>
        {emptyReason ? <code>{emptyReason}</code> : null}
      </div>
    );
  }

  const { bars, x, y, step, plotBottom, volumeMax } = geometry;
  const bodyWidth = Math.max(1, Math.min(14, step * 0.62));
  const active = hover === null ? null : bars[hover];
  const status = quality?.status ?? "UNKNOWN";

  return (
    <div className="chart">
      <svg viewBox={`0 0 ${WIDTH} ${HEIGHT}`} role="img" aria-label={`${t(language, "candles")} · ${bars.length} × ${intervalMs / 1000}s`}>
        {[0, 1, 2, 3, 4].map((tick) => {
          const price = geometry.low + ((geometry.high - geometry.low) * tick) / 4;
          const yy = y(price);
          return (
            <g key={tick}>
              <line x1={PAD.left} x2={WIDTH - PAD.right} y1={yy} y2={yy} className="grid" />
              <text x={WIDTH - PAD.right + 6} y={yy + 4} className="axis">
                {price.toFixed(price > 1000 ? 1 : 4)}
              </text>
            </g>
          );
        })}
        <defs>
          <clipPath id={`plot-clip-${series.as_of_ms}`}>
            <rect x={PAD.left} y={PAD.top} width={WIDTH - PAD.left - PAD.right} height={plotBottom - PAD.top} />
          </clipPath>
        </defs>
        <g clipPath={`url(#plot-clip-${series.as_of_ms})`}>
          {bars.map((bar, index) => {
            const up = Number(bar.close) >= Number(bar.open);
            const colour = up ? "var(--candle-up)" : "var(--candle-down)";
            const cx = x(index);
            const openY = y(Number(bar.open));
            const closeY = y(Number(bar.close));
            const top = Math.min(openY, closeY);
            const body = Math.max(1, Math.abs(closeY - openY));
            return (
              <g key={bar.opened_ms} className="bar" onMouseEnter={() => setHover(index)} onMouseLeave={() => setHover(null)}>
                <line x1={cx} x2={cx} y1={y(Number(bar.high))} y2={y(Number(bar.low))} stroke={colour} />
                <rect x={cx - bodyWidth / 2} y={top} width={bodyWidth} height={body} fill={colour} opacity={bar.partial ? 0.55 : 1} />
                <rect x={cx - step / 2} y={PAD.top} width={step} height={plotBottom - PAD.top} fill="transparent" />
              </g>
            );
          })}
        </g>
        {volumeMax > 0
          ? bars.map((bar, index) => {
              const height = (Number(bar.volume ?? 0) / volumeMax) * 40;
              return (
                <rect
                  key={`v-${bar.opened_ms}`}
                  x={x(index) - bodyWidth / 2}
                  y={HEIGHT - PAD.bottom - height}
                  width={bodyWidth}
                  height={height}
                  className="volume"
                />
              );
            })
          : null}
        {bars[0]?.partial ? (
          <text x={PAD.left + 2} y={PAD.top + 12} className="edge">
            {t(language, "partial")}
          </text>
        ) : null}
        {bars[bars.length - 1]?.partial ? (
          <text x={WIDTH - PAD.right - 60} y={PAD.top + 12} className="edge">
            {t(language, "partial")}
          </text>
        ) : null}
      </svg>
      <div className="chart-meta">
        <span className={`badge ${status === "COMPLETE" ? "badge-ok" : "badge-warn"}`}>
          {t(language, "quality")}: {status}
        </span>
        <span>{`${bars.length} × ${intervalMs / 1000}s`}</span>
        {active ? (
          <span className="readout">
            {`${t(language, "openPrice")} ${active.open} · ${t(language, "highPrice")} ${active.high} · ${t(language, "lowPrice")} ${active.low} · ${t(language, "closePrice")} ${active.close}`}
            {active.volume !== null ? ` · ${t(language, "volume")} ${active.volume}` : ""}
            {active.partial ? ` · ${t(language, "partial")}` : ""}
            {!active.order_confirmed ? ` · ${t(language, "orderUnconfirmed")}` : ""}
          </span>
        ) : (
          <span className="muted">{t(language, "partialEdges")}</span>
        )}
      </div>
    </div>
  );
}

export const CandleChart = memo(CandleChartImpl);
