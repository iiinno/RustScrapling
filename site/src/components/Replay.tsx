import { useEffect, useRef, useState } from "react";
import "./Replay.css";

// One cold RustScrapling trial: url index, verdict (0 = ok), seconds, tier (0 http, 1 browser, -1 none).
export type ReplayTrial = [url: number, verdict: number, seconds: number, tier: number];

interface Props {
  trials: ReplayTrial[];
  urls: { id: string; url: string }[];
  labels: { title: string; lanes: string[]; play: string; pause: string; summary: string };
}

type Lane = 0 | 1 | 2;
interface Dot {
  trial: ReplayTrial;
  lane: Lane;
  born: number;
  life: number;
}

// Purpose: the ladder is the product's one idea, so the hero shows it working
// on the real benchmark. Each square is one measured trial; it rides the HTTP
// rail, drops to the browser rail when it needed one, and falls out when it
// missed. Travel time grows with the trial's real duration.
const laneOf = (t: ReplayTrial): Lane => (t[1] !== 0 ? 2 : t[3] === 1 ? 1 : 0);
const lifeOf = (seconds: number) => 0.9 + Math.log10(1 + seconds * 10) * 1.1;
const SPAWN = 0.09;
const REST = 2.4;

export default function Replay({ trials, urls, labels }: Props) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const [playing, setPlaying] = useState(true);
  const [still, setStill] = useState(false);
  const [counts, setCounts] = useState<[number, number, number]>([0, 0, 0]);
  const [last, setLast] = useState<ReplayTrial | null>(null);
  const playingRef = useRef(true);
  playingRef.current = playing;

  useEffect(() => {
    const motion = matchMedia("(prefers-reduced-motion: reduce)");
    const decide = () => {
      setStill(motion.matches);
      if (motion.matches) setPlaying(false);
    };
    decide();
    motion.addEventListener("change", decide);
    return () => motion.removeEventListener("change", decide);
  }, []);

  useEffect(() => {
    const el = canvas.current;
    if (!el) return;
    const ctx = el.getContext("2d");
    if (!ctx) return;

    let w = 0;
    let h = 0;
    let colors = { ink: "#17130e", ink2: "#3d4650", oxide: "#a33a12", rule: "#b9b1a1", paper: "#ece7dc" };
    const readColors = () => {
      const cs = getComputedStyle(el);
      colors = {
        ink: cs.getPropertyValue("--ink").trim() || colors.ink,
        ink2: cs.getPropertyValue("--ink-2").trim() || colors.ink2,
        oxide: cs.getPropertyValue("--oxide").trim() || colors.oxide,
        rule: cs.getPropertyValue("--rule").trim() || colors.rule,
        paper: cs.getPropertyValue("--paper").trim() || colors.paper,
      };
    };
    const resize = () => {
      const box = el.getBoundingClientRect();
      const dpr = Math.min(2, devicePixelRatio || 1);
      w = box.width;
      h = box.height;
      el.width = Math.round(w * dpr);
      el.height = Math.round(h * dpr);
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    };

    // Geometry, recomputed from the current size every frame.
    const geo = () => {
      const y = [h * 0.2, h * 0.52, h * 0.84];
      return { y, x0: w * 0.02, gate: w * 0.26, fork: w * 0.58, end: w * 0.8, miss: w * 0.7 };
    };
    // Position along a lane's path for progress p in [0, 1].
    const at = (lane: Lane, p: number) => {
      const g = geo();
      const ease = (a: number, b: number, k: number) => a + (b - a) * (k * k * (3 - 2 * k));
      if (lane === 0) return { x: g.x0 + (g.end - g.x0) * p, y: g.y[0] };
      const drop = (p0: number, p1: number, xa: number, xb: number, ya: number, yb: number) => {
        const k = Math.min(1, Math.max(0, (p - p0) / (p1 - p0)));
        return { x: xa + (xb - xa) * k, y: ease(ya, yb, k) };
      };
      if (p < 0.3) return { x: g.x0 + ((g.gate - g.x0) * p) / 0.3, y: g.y[0] };
      if (p < 0.45) return drop(0.3, 0.45, g.gate, g.gate + w * 0.08, g.y[0], g.y[1]);
      if (lane === 1) return { x: g.gate + w * 0.08 + ((g.end - g.gate - w * 0.08) * (p - 0.45)) / 0.55, y: g.y[1] };
      if (p < 0.75) return { x: g.gate + w * 0.08 + ((g.fork - g.gate - w * 0.08) * (p - 0.45)) / 0.3, y: g.y[1] };
      return drop(0.75, 1, g.fork, g.miss, g.y[1], g.y[2]);
    };

    let dots: Dot[] = [];
    let next = 0;
    let clock = 0;
    let spawnAt = 0;
    let done: [number, number, number] = [0, 0, 0];
    let prev = performance.now();
    let frame = 0;
    let visible = true;

    const reset = () => {
      dots = [];
      next = 0;
      clock = 0;
      spawnAt = 0;
      done = [0, 0, 0];
      setCounts([0, 0, 0]);
    };

    const drawRails = () => {
      const g = geo();
      ctx.lineCap = "butt";
      ctx.strokeStyle = colors.rule;
      ctx.lineWidth = 2;
      ctx.beginPath();
      ctx.moveTo(g.x0, g.y[0]);
      ctx.lineTo(g.end, g.y[0]);
      ctx.moveTo(g.gate, g.y[0]);
      ctx.bezierCurveTo(g.gate + w * 0.04, g.y[0], g.gate + w * 0.04, g.y[1], g.gate + w * 0.08, g.y[1]);
      ctx.lineTo(g.end, g.y[1]);
      ctx.moveTo(g.fork, g.y[1]);
      ctx.bezierCurveTo(g.fork + w * 0.06, g.y[1], g.fork + w * 0.06, g.y[2], g.miss, g.y[2]);
      ctx.stroke();
      // Rungs between the rails, the motif of the whole site.
      ctx.strokeStyle = colors.rule;
      ctx.lineWidth = 1;
      for (let x = g.gate + w * 0.1; x < g.end; x += 22) {
        ctx.beginPath();
        ctx.moveTo(x, g.y[0] + 6);
        ctx.lineTo(x, g.y[1] - 6);
        ctx.stroke();
      }
      ctx.fillStyle = colors.ink;
      ctx.fillRect(g.end, g.y[0] - 14, 4, 28);
      ctx.fillRect(g.end, g.y[1] - 14, 4, 28);
      ctx.fillStyle = colors.oxide;
      ctx.fillRect(g.miss - 2, g.y[2] - 10, 4, 20);
    };

    const draw = (fin: [number, number, number]) => {
      ctx.clearRect(0, 0, w, h);
      drawRails();
      const g = geo();
      for (const d of dots) {
        const p = Math.min(1, (clock - d.born) / d.life);
        const { x, y } = at(d.lane, p);
        ctx.fillStyle = d.lane === 2 ? colors.oxide : d.lane === 1 ? colors.oxide : colors.ink;
        const s = d.lane === 0 ? 6 : 8;
        if (d.lane === 2) {
          ctx.globalAlpha = 1;
          ctx.fillRect(x - s / 2, y - s / 2, s, s);
        } else {
          ctx.fillRect(x - s / 2, y - s / 2, s, s);
          ctx.globalAlpha = 0.25;
          const back = at(d.lane, Math.max(0, p - 0.06));
          ctx.fillRect(Math.min(back.x, x) - s / 2, y - 1, Math.abs(x - back.x), 2);
          ctx.globalAlpha = 1;
        }
      }
      // Tallies at the end of each rail: one short bar per finished trial.
      const tally = (lane: Lane, n: number, color: string, x: number) => {
        ctx.fillStyle = color;
        const per = Math.max(4, Math.floor((w - x - 96) / 4));
        for (let i = 0; i < n; i++) {
          const col = Math.floor(i / 6);
          const row = i % 6;
          const px = x + 10 + (col % per) * 4;
          const py = g.y[lane] - 12 + row * 4 + Math.floor(col / per) * 28;
          ctx.fillRect(px, py, 3, 3);
        }
      };
      tally(0, fin[0], colors.ink, g.end + 4);
      tally(1, fin[1], colors.oxide, g.end + 4);
      tally(2, fin[2], colors.oxide, g.miss + 2);
    };

    const step = (now: number) => {
      frame = requestAnimationFrame(step);
      const dt = Math.min(0.05, (now - prev) / 1000);
      prev = now;
      if (!playingRef.current || !visible) return;
      clock += dt;
      while (next < trials.length && clock >= spawnAt) {
        const t = trials[next];
        dots.push({ trial: t, lane: laneOf(t), born: spawnAt, life: lifeOf(t[2]) });
        next += 1;
        spawnAt += SPAWN;
      }
      let changed = false;
      dots = dots.filter((d) => {
        if (clock - d.born < d.life) return true;
        done = [...done] as [number, number, number];
        done[d.lane] += 1;
        changed = true;
        setLast(d.trial);
        return false;
      });
      if (changed) setCounts(done);
      draw(done);
      if (next >= trials.length && dots.length === 0 && clock > spawnAt + REST) reset();
    };

    const staticFrame = () => {
      const fin: [number, number, number] = [0, 0, 0];
      for (const t of trials) fin[laneOf(t)] += 1;
      dots = [];
      setCounts(fin);
      draw(fin);
    };

    readColors();
    resize();
    const ro = new ResizeObserver(() => {
      resize();
      if (still) staticFrame();
    });
    ro.observe(el);
    const mo = new MutationObserver(() => {
      readColors();
      if (still) staticFrame();
    });
    mo.observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
    const io = new IntersectionObserver(([e]) => {
      visible = e.isIntersecting;
    });
    io.observe(el);

    if (still) staticFrame();
    else frame = requestAnimationFrame(step);
    return () => {
      cancelAnimationFrame(frame);
      ro.disconnect();
      mo.disconnect();
      io.disconnect();
    };
  }, [trials, still]);

  const host = (i: number) => new URL(urls[i].url).hostname.replace(/^www\./, "");
  return (
    <figure className="replay">
      <figcaption className="replay-head">
        <span className="mono replay-title">{labels.title}</span>
        {!still && (
          <button type="button" className="replay-toggle mono" onClick={() => setPlaying((p) => !p)} aria-pressed={!playing}>
            {playing ? labels.pause : labels.play}
          </button>
        )}
      </figcaption>
      <div className="replay-body">
        <canvas ref={canvas} className="replay-canvas" role="img" aria-label={labels.summary} />
        <ol className="replay-lanes" aria-hidden="true">
          {labels.lanes.map((name, i) => (
            <li key={name} data-lane={i}>
              <span className="replay-lane-name">{name}</span>
              <strong className="replay-count">{counts[i]}</strong>
            </li>
          ))}
        </ol>
      </div>
      <p className="replay-ticker mono" aria-hidden="true">
        {last ? (
          <>
            <b>{urls[last[0]].id}</b> {host(last[0])}
            <span>{last[1] !== 0 ? "missed" : last[3] === 1 ? "browser" : "http"}</span>
            <span>{last[2].toFixed(2)} s</span>
          </>
        ) : (
          <span>&nbsp;</span>
        )}
      </p>
    </figure>
  );
}
