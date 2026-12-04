import { useEffect, useRef, useState } from "react";
import "./Ladder.css";

export interface Rung {
  name: string;
  engine: string;
  body: string;
  figure?: string;
  figureLabel?: string;
}

// The pinned ladder (MOTION 3). Purpose: the request visibly descends only as
// far as it has to, which is the one idea the product is built on. Server
// render and reduced motion both get the plain list, so nothing depends on it.
export default function Ladder({ rungs }: { rungs: Rung[] }) {
  const section = useRef<HTMLElement>(null);
  const [pinned, setPinned] = useState(false);
  const [progress, setProgress] = useState(0);

  useEffect(() => {
    const motion = matchMedia("(prefers-reduced-motion: reduce)");
    const wide = matchMedia("(min-width: 900px)");
    const decide = () => setPinned(!motion.matches && wide.matches);
    decide();
    motion.addEventListener("change", decide);
    wide.addEventListener("change", decide);
    return () => {
      motion.removeEventListener("change", decide);
      wide.removeEventListener("change", decide);
    };
  }, []);

  useEffect(() => {
    if (!pinned) return;
    let frame = 0;
    const update = () => {
      frame = 0;
      const el = section.current;
      if (!el) return;
      const box = el.getBoundingClientRect();
      const travel = box.height - innerHeight;
      const p = travel > 0 ? Math.min(1, Math.max(0, -box.top / travel)) : 0;
      setProgress(p);
    };
    const onScroll = () => {
      if (!frame) frame = requestAnimationFrame(update);
    };
    update();
    addEventListener("scroll", onScroll, { passive: true });
    addEventListener("resize", onScroll);
    return () => {
      removeEventListener("scroll", onScroll);
      removeEventListener("resize", onScroll);
      if (frame) cancelAnimationFrame(frame);
    };
  }, [pinned]);

  if (!pinned) {
    return (
      <ol className="ladder-list">
        {rungs.map((r, i) => (
          <li key={r.name}>
            <span className="ladder-index mono">0{i + 1}</span>
            <h3>{r.name}</h3>
            <p className="ladder-engine mono">{r.engine}</p>
            <p>{r.body}</p>
            {r.figure && (
              <p className="ladder-figure">
                <strong>{r.figure}</strong> <span>{r.figureLabel}</span>
              </p>
            )}
          </li>
        ))}
      </ol>
    );
  }

  const active = Math.min(rungs.length - 1, Math.floor(progress * rungs.length));
  const r = rungs[active];
  return (
    <section
      ref={section}
      className="ladder-pin"
      style={{ height: `${rungs.length * 90 + 40}vh` }}
      aria-label="The fetch ladder"
    >
      <div className="ladder-stage">
        <ol className="ladder-names" aria-hidden="true">
          {rungs.map((x, i) => (
            <li key={x.name} data-state={i < active ? "passed" : i === active ? "here" : "below"}>
              {x.name}
            </li>
          ))}
        </ol>
        <div className="ladder-track" aria-hidden="true">
          <div className="ladder-token" style={{ top: `calc(${progress} * (100% - 56px))` }} />
        </div>
        <div className="ladder-copy" aria-live="polite">
          <span className="ladder-index mono">
            0{active + 1} / 0{rungs.length}
          </span>
          <h3 className="visually-hidden">{r.name}</h3>
          <p className="ladder-engine mono">{r.engine}</p>
          <p className="ladder-body">{r.body}</p>
          {r.figure && (
            <p className="ladder-figure">
              <strong>{r.figure}</strong> <span>{r.figureLabel}</span>
            </p>
          )}
        </div>
      </div>
    </section>
  );
}
