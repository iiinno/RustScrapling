import { useRef, useState, type KeyboardEvent } from "react";
import "./Install.css";

export interface Route {
  id: string;
  label: string;
  note: string;
  command: string;
  status?: string;
}

type Copy = "idle" | "copied" | "failed";

// Tabs follow the ARIA tabs pattern: arrow keys move between routes, and the
// copy button reports success or failure, so it is never a silent control.
export interface InstallLabels {
  tablist: string;
  copy: string;
  copied: string;
  failed: string;
}

export default function Install({ routes, labels }: { routes: Route[]; labels: InstallLabels }) {
  const [active, setActive] = useState(0);
  const [copy, setCopy] = useState<Copy>("idle");
  const tabs = useRef<(HTMLButtonElement | null)[]>([]);
  const route = routes[active];

  const select = (i: number) => {
    setActive(i);
    setCopy("idle");
    tabs.current[i]?.focus();
  };

  const onKey = (e: KeyboardEvent<HTMLButtonElement>) => {
    if (e.key === "ArrowRight") select((active + 1) % routes.length);
    else if (e.key === "ArrowLeft") select((active - 1 + routes.length) % routes.length);
    else if (e.key === "Home") select(0);
    else if (e.key === "End") select(routes.length - 1);
    else return;
    e.preventDefault();
  };

  const onCopy = async () => {
    try {
      await navigator.clipboard.writeText(route.command);
      setCopy("copied");
    } catch {
      setCopy("failed");
    }
  };

  return (
    <div className="install">
      <div className="install-tabs" role="tablist" aria-label={labels.tablist}>
        {routes.map((r, i) => (
          <button
            key={r.id}
            ref={(el) => {
              tabs.current[i] = el;
            }}
            id={`tab-${r.id}`}
            role="tab"
            type="button"
            aria-selected={i === active}
            aria-controls={`panel-${r.id}`}
            tabIndex={i === active ? 0 : -1}
            onClick={() => select(i)}
            onKeyDown={onKey}
          >
            {r.label}
          </button>
        ))}
      </div>
      <div className="install-panel" role="tabpanel" id={`panel-${route.id}`} aria-labelledby={`tab-${route.id}`}>
        {route.status && <p className="install-status">{route.status}</p>}
        <pre>
          <code>{route.command}</code>
        </pre>
        <div className="install-actions">
          <button type="button" className="button" onClick={onCopy}>
            {labels.copy}
          </button>
          <span className="install-feedback" role="status">
            {copy === "copied" && labels.copied}
            {copy === "failed" && labels.failed}
          </span>
        </div>
        <p className="install-note">{route.note}</p>
      </div>
    </div>
  );
}
