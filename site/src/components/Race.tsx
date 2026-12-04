import { useEffect, useRef, useState } from "react";
import "./Race.css";

interface Runner {
  id: string;
  name: string;
  variant: string;
  p50: number;
  ok: number;
  n: number;
}

interface Props {
  runners: Runner[];
  labels: { start: string; again: string; done: string; body: string };
}

// Purpose: a median of 0.30 s against 8.07 s is abstract as two numbers.
// Played at real speed, the reader waits the eight seconds themselves.
// Reduced motion shows the finished race; the button replays it on request.
export default function Race({ runners, labels }: Props) {
  const max = Math.max(...runners.map((r) => r.p50));
  const [t, setT] = useState(max);
  const [running, setRunning] = useState(false);
  const [started, setStarted] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  const frame = useRef(0);

  const run = () => {
    cancelAnimationFrame(frame.current);
    const t0 = performance.now();
    setRunning(true);
    setStarted(true);
    setT(0);
    const tick = (now: number) => {
      const s = (now - t0) / 1000;
      if (s >= max) {
        setT(max);
        setRunning(false);
        return;
      }
      setT(s);
      frame.current = requestAnimationFrame(tick);
    };
    frame.current = requestAnimationFrame(tick);
  };

  // Start once, the first time the race is fully on screen.
  useEffect(() => {
    const el = box.current;
    if (!el || matchMedia("(prefers-reduced-motion: reduce)").matches) return;
    setT(0);
    const io = new IntersectionObserver(
      ([e]) => {
        if (e.isIntersecting) {
          io.disconnect();
          run();
        }
      },
      { threshold: 0.6 },
    );
    io.observe(el);
    return () => {
      io.disconnect();
      cancelAnimationFrame(frame.current);
    };
  }, []);

  return (
    <div className="race" ref={box}>
      <div className="race-top">
        <div className="race-clock" aria-hidden="true">
          <span className="race-time">{t.toFixed(2)}</span>
          <span className="race-unit">s</span>
        </div>
        <p className="race-body">{labels.body}</p>
      </div>
      <ol className="race-lanes">
        {runners.map((r) => {
          const fin = t >= r.p50;
          const ours = r.id.startsWith("rustscrapling");
          return (
            <li key={r.id} data-ours={ours || undefined} data-fin={fin || undefined}>
              <span className="race-name">
                <strong>{r.name}</strong> <span>{r.variant}</span>
              </span>
              <span className="race-track">
                <span className="race-bar" style={{ width: `${(Math.min(t, r.p50) / max) * 100}%` }} />
              </span>
              <span className="race-result mono">
                {fin ? `${r.p50.toFixed(2)} s` : ""}
                <span className="visually-hidden">
                  {`${r.name} ${r.variant}: ${r.p50.toFixed(2)} s, ${r.ok}/${r.n}`}
                </span>
              </span>
            </li>
          );
        })}
      </ol>
      <button type="button" className="button race-go" onClick={run} disabled={running}>
        {started ? labels.again : labels.start}
      </button>
    </div>
  );
}
