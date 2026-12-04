// Builds src/data/bench.json from the committed benchmark rows.
// Every number the site shows is computed here from bench/results/public,
// so nothing on the page is typed in by hand.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const here = dirname(fileURLToPath(import.meta.url));
const repo = join(here, "..", "..");
const pub = join(repo, "bench", "results", "public");
const rows = readFileSync(join(pub, "fair-20261204-merged-v2.jsonl"), "utf8")
  .split("\n")
  .filter(Boolean)
  .map((line) => JSON.parse(line));
const meta = JSON.parse(readFileSync(join(pub, "fair-20261204-075517-9d24c69.meta.json"), "utf8"));

const TOOLS = [
  ["rustscrapling_cold", "RustScrapling", "cold, one process per URL"],
  ["rustscrapling_warm", "RustScrapling", "warm, through the daemon"],
  ["scrapling_stealthy", "Scrapling v0.5", "StealthyFetcher"],
  ["scrapling_fetcher", "Scrapling v0.5", "Fetcher"],
  ["camoufox", "Camoufox", ""],
  ["playwright", "Playwright", "Chromium"],
  ["crawl4ai", "Crawl4AI", ""],
  ["curl_cffi", "curl_cffi", ""],
];
const CATEGORIES = {
  A: "Documentation",
  B: "Rendered by JavaScript",
  C: "Cloudflare and bot checks",
  D: "General and Japanese",
};

const urls = [...new Map(rows.map((r) => [r.url_id, { id: r.url_id, url: r.url, category: r.category }])).values()]
  .sort((a, b) => a.id.localeCompare(b.id));
const urlIndex = new Map(urls.map((u, i) => [u.id, i]));
const toolIndex = new Map(TOOLS.map(([id], i) => [id, i]));

const median = (v) => {
  const s = [...v].sort((a, b) => a - b);
  const m = s.length >> 1;
  return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
};
const p90 = (v) => {
  const s = [...v].sort((a, b) => a - b);
  return s[Math.max(0, Math.ceil(0.9 * s.length) - 1)];
};
// Wilson 95% interval, as bench/fair/report.py.
const wilson = (k, n) => {
  if (!n) return [0, 0];
  const z = 1.959964, p = k / n, d = 1 + (z * z) / n;
  const c = (p + (z * z) / (2 * n)) / d;
  const h = (z * Math.sqrt((p * (1 - p)) / n + (z * z) / (4 * n * n))) / d;
  return [Math.max(0, c - h), Math.min(1, c + h)];
};
const round = (x, d = 2) => Math.round(x * 10 ** d) / 10 ** d;

const usable = rows.filter((r) => !r.error_route);
function summarize(subset) {
  const ok = subset.filter((r) => r.verdict === "ok");
  const time = ok.map((r) => r.elapsed_s);
  return {
    n: subset.length,
    ok: ok.length,
    ci: wilson(ok.length, subset.length).map((x) => round(x, 3)),
    p50: time.length ? round(median(time)) : null,
    p90: time.length ? round(p90(time)) : null,
    rss: subset.length ? Math.round(median(subset.map((r) => r.peak_rss_mb))) : null,
  };
}

const tools = TOOLS.map(([id, name, variant]) => {
  const mine = usable.filter((r) => r.tool === id);
  const byCategory = Object.fromEntries(
    Object.keys(CATEGORIES).map((c) => [c, summarize(mine.filter((r) => r.category === c))]),
  );
  return { id, name, variant, all: summarize(mine), byCategory };
});

// Per URL x tool: successes out of trials, for the report's matrix.
const matrix = urls.map((u) =>
  TOOLS.map(([id]) => {
    const cell = usable.filter((r) => r.url_id === u.id && r.tool === id);
    return [cell.filter((r) => r.verdict === "ok").length, cell.length];
  }),
);

// Every trial, compact: [tool, url, ok(1/0), verdict, seconds, rss MB].
const VERDICTS = ["ok", "captcha", "consent", "block", "throttle", "empty", "error", "timeout"];
const trials = usable.map((r) => [
  toolIndex.get(r.tool),
  urlIndex.get(r.url_id),
  VERDICTS.indexOf(r.verdict),
  round(r.elapsed_s, 3),
  Math.round(r.peak_rss_mb),
  r.tier === "http" ? 0 : r.tier === "browser" ? 1 : -1,
]);

const tierOf = (tool) => {
  const ok = usable.filter((r) => r.tool === tool && r.verdict === "ok");
  const count = (t) => ok.filter((r) => r.tier === t).length;
  return { ok: ok.length, http: count("http"), browser: count("browser") };
};

// Head to head with upstream: RustScrapling cold against both Scrapling v0.5
// fetchers, on the same trials. Ratios are computed on the page from these.
const H2H = ["rustscrapling_cold", "scrapling_fetcher", "scrapling_stealthy"];
const sum = (v) => v.reduce((a, b) => a + b, 0);
const profile = (id) => {
  const mine = usable.filter((r) => r.tool === id);
  const ok = mine.filter((r) => r.verdict === "ok");
  const cpu = mine.map((r) => r.cpu_s ?? 0);
  return {
    id,
    n: mine.length,
    ok: ok.length,
    timeouts: mine.filter((r) => r.verdict === "timeout").length,
    blocked: mine.filter((r) => ["captcha", "block", "consent", "throttle"].includes(r.verdict)).length,
    empty: mine.filter((r) => r.verdict === "empty").length,
    p50: round(median(ok.map((r) => r.elapsed_s))),
    p90: round(p90(ok.map((r) => r.elapsed_s))),
    slowest: round(Math.max(...ok.map((r) => r.elapsed_s)), 1),
    under1s: ok.filter((r) => r.elapsed_s < 1).length,
    cpuP50: round(median(cpu), 3),
    cpuSum: round(sum(cpu), 1),
    wallSum: round(sum(mine.map((r) => r.elapsed_s)), 1),
    rssP50: Math.round(median(mine.map((r) => r.peak_rss_mb))),
    rssMax: Math.round(Math.max(...mine.map((r) => r.peak_rss_mb))),
  };
};
// Per URL: successes and the median successful time for each tool.
const perUrl = urls.map((u) =>
  H2H.map((id) => {
    const cell = usable.filter((r) => r.url_id === u.id && r.tool === id);
    const ok = cell.filter((r) => r.verdict === "ok");
    return [ok.length, ok.length ? round(median(ok.map((r) => r.elapsed_s)), 3) : null];
  }),
);
const duel = (j) => {
  const both = perUrl.filter((c) => c[0][0] && c[j][0]);
  return {
    both: both.length,
    faster: both.filter((c) => c[0][1] < c[j][1]).length,
    more: perUrl.filter((c) => c[0][0] > c[j][0]).length,
    fewer: perUrl.filter((c) => c[0][0] < c[j][0]).length,
    onlyOurs: perUrl.map((c, i) => (c[0][0] && !c[j][0] ? urls[i].id : null)).filter(Boolean),
    onlyTheirs: perUrl.map((c, i) => (!c[0][0] && c[j][0] ? urls[i].id : null)).filter(Boolean),
  };
};
const headToHead = {
  tools: H2H.map(profile),
  perUrl,
  vsFetcher: duel(1),
  vsStealthy: duel(2),
};

const out = {
  generatedFrom: ["fair-20261204-merged-v2.jsonl", "fair-20261204-075517-9d24c69.meta.json"],
  totalTrials: rows.length,
  routeFailures: rows.length - usable.length,
  urlCount: urls.length,
  iterations: meta.iterations,
  trialTimeout: meta.trial_timeout_s,
  startedAt: meta.started_at,
  machine: { cpu: meta.cpu_model, os: meta.os, network: "residential fixed line", proxy: "none" },
  versions: { ...meta.packages, rustscrapling: meta.rustscrapling.version, chrome: meta.rustscrapling.chrome },
  categories: CATEGORIES,
  verdicts: VERDICTS,
  urls,
  tools,
  matrix,
  trials,
  tiers: { cold: tierOf("rustscrapling_cold"), warm: tierOf("rustscrapling_warm") },
  headToHead,
};
const dataDir = join(here, "..", "src", "data");
mkdirSync(dataDir, { recursive: true });
writeFileSync(join(dataDir, "bench.json"), JSON.stringify(out));
console.log(`bench.json: ${trials.length} trials, ${urls.length} URLs, ${tools.length} tools`);
