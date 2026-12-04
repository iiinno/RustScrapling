import { useEffect, useMemo, useRef, useState } from "react";
import "./Swarm.css";

type Trial = [tool: number, url: number, verdict: number, seconds: number, rss: number, tier?: number];

export interface SwarmLabels {
  pages: string;
  measure: string;
  all: string;
  time: string;
  memory: string;
  ok: string;
  fail: string;
  timeAxis: string;
  memAxis: string;
  empty: string;
  aria: string;
}

interface Props {
  tools: { id: string; name: string; variant: string; all: { ok: number; n: number } }[];
  urls: { id: string; url: string; category: string }[];
  verdicts: string[];
  categories: Record<string, string>;
  trials: Trial[];
  labels: SwarmLabels;
}

type Metric = "time" | "memory";
const AXES: Record<Metric, { min: number; max: number; ticks: number[]; unit: string }> = {
  time: { min: 0.05, max: 32, ticks: [0.1, 0.3, 1, 3, 10, 30], unit: "s" },
  memory: { min: 20, max: 2500, ticks: [30, 100, 300, 1000, 2000], unit: "MB" },
};

// Deterministic jitter so the swarm does not reshuffle between renders.
const jitter = (i: number) => {
  const x = Math.sin(i * 12.9898) * 43758.5453;
  return x - Math.floor(x) - 0.5;
};

// Purpose: show every trial instead of a single average, so a fast failure
// cannot hide behind a median and the spread of each tool is visible.
export default function Swarm({ tools, urls, verdicts, categories, trials, labels }: Props) {
  const [category, setCategory] = useState<string>("all");
  const [metric, setMetric] = useState<Metric>("time");
  const [hover, setHover] = useState<{ t: Trial; x: number; y: number } | null>(null);
  const [width, setWidth] = useState(720);
  const plot = useRef<HTMLDivElement>(null);
  const grid = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const el = plot.current;
    if (!el) return;
    const ro = new ResizeObserver(([entry]) => setWidth(Math.max(240, entry.contentRect.width)));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const shown = useMemo(
    () => trials.filter((t) => category === "all" || urls[t[1]].category === category),
    [trials, urls, category],
  );

  const axis = AXES[metric];
  const pad = 22;
  const x = (v: number) => {
    const c = Math.min(axis.max, Math.max(axis.min, v));
    return pad + ((Math.log(c) - Math.log(axis.min)) / (Math.log(axis.max) - Math.log(axis.min))) * (width - pad * 2);
  };
  const rowH = 46;
  const valueOf = (t: Trial) => (metric === "time" ? t[3] : t[4]);

  const counts = tools.map((_, i) => {
    const mine = shown.filter((t) => t[0] === i);
    return { ok: mine.filter((t) => t[2] === 0).length, n: mine.length };
  });

  return (
    <div className="swarm">
      <div className="swarm-controls">
        <fieldset>
          <legend>{labels.pages}</legend>
          {["all", ...Object.keys(categories)].map((c) => (
            <button
              key={c}
              type="button"
              aria-pressed={category === c}
              onClick={() => setCategory(c)}
            >
              {c === "all" ? labels.all : `${c}. ${categories[c]}`}
            </button>
          ))}
        </fieldset>
        <fieldset>
          <legend>{labels.measure}</legend>
          {(["time", "memory"] as Metric[]).map((m) => (
            <button key={m} type="button" aria-pressed={metric === m} onClick={() => setMetric(m)}>
              {m === "time" ? labels.time : labels.memory}
            </button>
          ))}
        </fieldset>
      </div>

      <p className="swarm-legend">
        <span className="dot ok" aria-hidden="true" /> {labels.ok}
        <span className="dot fail" aria-hidden="true" /> {labels.fail}
        <span className="swarm-axis-label">{metric === "time" ? labels.timeAxis : labels.memAxis}</span>
      </p>

      {shown.length === 0 ? (
        <p className="swarm-empty">{labels.empty}</p>
      ) : (
        <div className="swarm-grid" ref={grid}>
          {tools.map((tool, i) => {
            const mine = shown.filter((t) => t[0] === i);
            const ours = tool.id.startsWith("rustscrapling");
            return (
              <div className="swarm-row" key={tool.id} data-ours={ours || undefined}>
                <div className="swarm-name">
                  <strong>{tool.name}</strong>
                  {tool.variant && <span>{tool.variant}</span>}
                  <span className="mono swarm-count">
                    {counts[i].ok}/{counts[i].n} ok
                  </span>
                </div>
                <div className="swarm-plot" ref={i === 0 ? plot : undefined}>
                  <svg
                    width={width}
                    height={rowH}
                    role="img"
                    aria-label={labels.aria.replace("{name}", `${tool.name} ${tool.variant}`).replace("{ok}", String(counts[i].ok)).replace("{n}", String(counts[i].n))}
                    onMouseLeave={() => setHover(null)}
                  >
                    <line x1={pad} x2={width - pad} y1={rowH / 2} y2={rowH / 2} className="swarm-base" />
                    {mine.map((t, k) => {
                      const cx = x(valueOf(t));
                      const cy = rowH / 2 + jitter(k + i * 997) * (rowH - 14);
                      return (
                        <circle
                          key={k}
                          cx={cx}
                          cy={cy}
                          r={3.2}
                          className={t[2] === 0 ? "ok" : "fail"}
                          onMouseEnter={(e) => {
                            const box = grid.current?.getBoundingClientRect();
                            if (box) setHover({ t, x: e.clientX - box.left, y: e.clientY - box.top });
                          }}
                        />
                      );
                    })}
                  </svg>
                </div>
              </div>
            );
          })}
          <div className="swarm-row swarm-ticks" aria-hidden="true">
            <div />
            <div className="swarm-plot">
              <svg width={width} height={22}>
                {axis.ticks.map((v) => (
                  <g key={v} transform={`translate(${x(v)},0)`}>
                    <line y1={0} y2={6} />
                    <text y={18} textAnchor="middle">
                      {v}
                      {axis.unit}
                    </text>
                  </g>
                ))}
              </svg>
            </div>
          </div>
          {hover && (
            <div
              className="swarm-tip mono"
              role="status"
              style={{ left: Math.min(hover.x + 12, (grid.current?.clientWidth ?? 600) - 230), top: hover.y + 14 }}
            >
              {urls[hover.t[1]].id} {new URL(urls[hover.t[1]].url).hostname}
              <br />
              {verdicts[hover.t[2]]}, {hover.t[3]} s, {hover.t[4]} MB
            </div>
          )}
        </div>
      )}
    </div>
  );
}
