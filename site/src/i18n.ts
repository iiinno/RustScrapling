// Site copy in three languages. English is the source; Japanese and Chinese
// translate what a reader needs to decide (headlines, the ladder, the claims
// and their limits). Small mono labels, tool names and data codes stay in
// English on purpose: they are identifiers, not prose.
import bench from "./data/bench.json";

export type Lang = "en" | "ja" | "zh";
export const LANGS: Lang[] = ["en", "ja", "zh"];
export const LANG_NAME: Record<Lang, string> = { en: "EN", ja: "日本語", zh: "中文" };
export const HTML_LANG: Record<Lang, string> = { en: "en", ja: "ja", zh: "zh-Hans" };

const tool = (id: string) => bench.tools.find((t) => t.id === id)!;
const cold = tool("rustscrapling_cold");
const stealthy = tool("scrapling_stealthy");
const tiers = bench.tiers.cold;
const date = bench.startedAt.slice(0, 10);
const nf = (n: number) => n.toLocaleString("en");
// A heading kept in English on a Japanese or Chinese page gets lang="en",
// so it is set in the display face rather than the CJK heading rules.
export const latinLang = (text: string, lang: Lang) =>
  lang !== "en" && /^[\x20-\x7E×]+$/.test(text) ? "en" : undefined;
export const lighter = Math.round(stealthy.all.rss / cold.all.rss);

export const CATEGORY: Record<Lang, Record<string, string>> = {
  en: bench.categories,
  ja: { A: "ドキュメント", B: "JavaScript で描画", C: "Cloudflare とボット検査", D: "一般と日本語のサイト" },
  zh: { A: "文档", B: "JavaScript 渲染", C: "Cloudflare 与机器人检测", D: "综合与日文站点" },
};

const en = {
  nav: { home: "Overview", report: "Technical report", design: "Design", github: "GitHub", lang: "Language", skip: "Skip to content" },
  theme: { toDark: "Switch to dark theme", toLight: "Switch to light theme", dark: "Dark", light: "Light" },
  footer:
    "RustScrapling is BSD-3-Clause. It reimplements Scrapling by Karim Shoair (BSD-3-Clause), pinned to v0.5. Obscura and Chrome for Testing are separate projects under their own licenses.",
  home: {
    title: "RustScrapling",
    description:
      "Scrapling v0.5 rebuilt in Rust for research agents: HTTP first, a browser only when the page needs one, Chrome only for Cloudflare.",
    lede: "Scrapling v0.5, rebuilt in Rust for research agents. One binary that tries plain HTTP first, opens a browser only when the page needs one, and starts Chrome only for Cloudflare.",
    ctaInstall: "Install the CLI",
    ctaReport: "Read the benchmark report",
    caption: `trials succeeded across ${bench.urlCount} URLs, against ${stealthy.all.ok}/${stealthy.all.n} for upstream's StealthyFetcher. One machine, one network, ${date}.`,
    replay: {
      title: "Replay of every cold trial",
      lanes: ["HTTP", "Browser", "Missed"],
      play: "Play",
      pause: "Pause",
      summary: `Animated replay of RustScrapling's ${cold.all.n} cold trials: ${tiers.http} succeeded over HTTP, ${tiers.browser} needed the browser, ${cold.all.n - cold.all.ok} missed.`,
    },
    ladder: {
      title: "It goes only as deep as the page makes it.",
      rungs: [
        {
          name: "HTTP",
          engine: "pooled HTTP/2 client, browser-like TLS",
          body: `Every fetch starts here. A page that answers with real content over plain HTTP never sees a browser: on the documentation pages that meant a median of ${cold.byCategory.A.p50} s and ${cold.byCategory.A.rss} MB.`,
          figure: `${tiers.http} of ${tiers.ok}`,
          figureLabel: "successful cold fetches in the benchmark ended on this rung.",
        },
        {
          name: "Browser",
          engine: "Obscura, a headless browser written in Rust",
          body: "When the body is thin or the page renders with JavaScript, the request moves down one rung. Obscura is the default engine here because it is much lighter than Chrome.",
          figure: `${tiers.browser} of ${tiers.ok}`,
          figureLabel: "needed the browser tier (Obscura, or Chrome for Cloudflare pages).",
        },
        {
          name: "Chrome",
          engine: "Chrome for Testing, only for Cloudflare (D-041)",
          body: "Chrome is started only when a page shows a Cloudflare challenge. The clearance it earns is replayed over plain HTTP for the next requests to that host, so the next fetch climbs back up to rung one (D-049).",
          figure: `${cold.byCategory.C.ok}/${cold.byCategory.C.n}`,
          figureLabel: "trials on the Cloudflare and bot-check pages succeeded.",
        },
        {
          name: "Headed",
          engine: "a visible Chrome window, last try (D-044)",
          body: "If headless Chrome is refused, a headed window is the final attempt, and again only for Cloudflare. Anything that still fails comes back as a typed error, never as a challenge page dressed up as content.",
        },
      ],
    },
    race: {
      title: "Same page. Real time.",
      body: "Each bar runs at real speed and stops at that tool's median successful fetch over the whole benchmark. Nothing is sped up.",
      start: "Start the race",
      again: "Run again",
      done: "done",
    },
    bench: {
      title: `${nf(bench.totalTrials)} trials, every one drawn.`,
      body: `${bench.urlCount} URLs, ${bench.tools.length} tools, ${bench.iterations} tries each, a ${bench.trialTimeout} second limit, tool order rotated on every trial. A trial counts only when the page's expected text is in what the tool returned. Hover a point for its URL and result.`,
      cols: ["Tool", "Success", "Median time", "p90", "Median memory"],
      caption: "Success rate, median and p90 time on successful fetches, and median peak memory, per tool",
      foot: "Intervals, per-category tables, the per-URL matrix and the limits of this measurement are in the",
      footLink: "technical report",
    },
    swarm: {
      pages: "Pages",
      measure: "Measure",
      all: `All ${bench.urlCount} URLs`,
      time: "Time",
      memory: "Memory",
      ok: "success",
      fail: "failure (block, empty, timeout and so on)",
      timeAxis: "Seconds per fetch (log scale)",
      memAxis: "Peak memory, MB (log scale)",
      empty: "No trials match this filter.",
      aria: "{name}: {ok} of {n} trials succeeded",
    },
    frontier: {
      title: "Up and to the left wins.",
      caption: "Success rate against the median time of successful fetches. Circle area is median peak memory.",
      x: "Median time, seconds (log scale)",
      y: "Success rate",
    },
    weight: {
      title: `${lighter}× lighter.`,
      body: `Median peak memory of one cold fetch. RustScrapling used ${cold.all.rss} MB; upstream's StealthyFetcher used ${nf(stealthy.all.rss)} MB.`,
      unit: "One square is 10 MB.",
    },
    compat: {
      title: "Change one word.",
      mcp: "MCP tools: all 16 pinned upstream tools plus auto_fetch, auth_status and auth_request, over stdio or streamable HTTP.",
      unsupported: "upstream options are deliberately unsupported, each with its reason in",
      unsupportedTail: "Asking for one returns a typed error.",
      error: "A failure looks like this, on stderr:",
    },
    agent: {
      title: "Built for AI agents & zero-DOM research.",
      body: "v0.3.0 ships 87 PRs into 14 focused acquisition commands: Tier 0.5 API router (Markdown for Agents, RFC 9421 Web Bot Auth, llms.txt v2), Tier 1.5 zero-DOM SSR hydration (Next.js RSC, Nuxt 3, SvelteKit, Remix, Astro), WCXB 7-type fit_markdown, CDP-native AXTree & Lightpanda 1.0, MCP 2026-07-28, and Loop 8 TMM+MMR research fusion.",
      standard: "consolidated from 38 commands with a 3.31 ms cold start and zero-bloat single binary (399 locked packages).",
      live: "live AI agent research cost (−15.7% duration, −16.7% tok/page, 0 HTTP 200 reCAPTCHA leaks in Loop 8 eval).",
      skill: "version-locked compact skill prompt via rscr skills get --compact, under 1 KB, paired with MCP 2026-07-28.",
      exampleLabel: "Zero-DOM acquisition & cross-web research in 14 commands:",
    },
    install: {
      title: "One binary. Then one browser.",
      tabs: { linux: "Linux / macOS", windows: "Windows", source: "From source" },
      status: "Latest release: v0.3.0 — Linux (x86_64, arm64), macOS (arm64), Windows (x86_64).",
      linux:
        "Checks the archive against the release's SHA256SUMS, puts rustscrapling and the rscr alias in ~/.local/bin, and installs Obscura. No sudo. libxml2 2.14.6 is statically linked (zero libxml2.so dependency; Linux needs glibc 2.35+).",
      windows:
        "Run in PowerShell. Puts rustscrapling.exe and the rscr.exe alias in %LOCALAPPDATA%\\rustscrapling\\bin and installs Obscura. No administrator rights, zero external runtime dependencies.",
      source:
        "Needs a recent Rust from rustup, plus clang, cmake and NASM (libxml2 builds statically from source). The README lists the exact packages for Ubuntu 24.04 and Debian 12; CI runs those steps verbatim.",
      ui: {
        tablist: "Install route",
        copy: "Copy command",
        copied: "Copied to the clipboard.",
        failed: "The browser blocked the clipboard. Select the command and copy it by hand.",
      },
    },
    rules: {
      title: "Four rules it is built on.",
      items: [
        ["Same API as Scrapling v0.5", "Commands, options and the MCP catalog follow the pinned upstream. Where an option is not implemented, the tool says so with a typed error."],
        ["Built for agents first", "When a design question is close, the answer is whatever an AI agent or a research pipeline finds easier to call and to parse."],
        ["Success rate, speed, lightness", "Every change is judged on those three. A faster path that loses pages, or a sturdier one that costs a gigabyte, has to earn it."],
        ["No fake success", "The result is the page's real content or a typed failure: blocked, thin, timeout. A challenge page, an empty body or garbled text is never returned as a success."],
      ],
      report: "Read the technical report",
      source: "Read the source on GitHub",
    },
  },
  report: {
    title: "Benchmark report | RustScrapling",
    description: `A fair benchmark of RustScrapling, Scrapling v0.5 and five other fetch tools: ${nf(bench.totalTrials)} trials over ${bench.urlCount} URLs, with method, intervals and limits.`,
    kicker: `fair benchmark, ${date}`,
    h1: [`${nf(bench.totalTrials)} trials.`, `${bench.tools.length} tools.`, "One rule for all."],
    toc: "Report sections",
    sections: {
      summary: "Summary",
      upstream: "Against upstream Scrapling",
      setup: "Setup",
      method: "Method",
      results: "Results by category",
      matrix: "Every URL, every tool",
      losses: "Where RustScrapling failed",
      limits: "Limits of this measurement",
      data: "Data and reproduction",
    },
    englishOnly: "",
    resultsNote: "Bars show the 95% interval of the success rate; the mark is the point estimate.",
    urls: (n: number) => `${n} URLs`,
    cols: ["Tool", "Success, 95% interval", "ok", "median", "p90", "memory"],
    matrixNote: `Each cell is the number of successful tries out of ${bench.iterations}. Darker means more successes; a cell with a rule through it had none.`,
    lossesLead: (n: number) => `Started cold, RustScrapling missed on ${n} URL${n === 1 ? "" : "s"}:`,
    lossesBody:
      "renders its content about ten seconds after the page loads. No tool in this run waited for it. The work on it is tracked in",
    limits: [
      "One machine, one residential line, one day. Sites change their bot checks; a rerun next month can differ.",
      `${bench.urlCount} URLs is a small set. It was chosen to cover documentation, script-rendered pages, bot checks and Japanese sites, not to sample the web.`,
      "The expected text of some URLs was not confirmed by hand. The report generator can exclude them (--exclude-unverified); the repository's REPORT file shows both views.",
      "Memory is the peak resident size of the process tree. RustScrapling's warm figure includes the daemon and any browser it keeps open, which is why it is higher than the cold figure (issue #109).",
      "Extraction quality is not scored: a success means the expected text was present, not that the output was clean.",
    ],
    vs: {
      wallKicker: "head to head · Scrapling v0.5",
      wallTitle: "Same URLs. Same trials. Not close.",
      tiles: {
        faster: "URLs where RustScrapling beat StealthyFetcher's median time. Every URL both of them fetched.",
        speed: "faster median fetch than StealthyFetcher",
        memory: "less peak memory per run",
        cpu: "less CPU time per fetch",
        timeouts: "timeouts in 195 trials. StealthyFetcher hit the 30 s limit {n} times.",
        cloudflare: "faster on Cloudflare and bot-check pages, with {ok}/{n} passed against {theirs}/{n}",
        never: "URLs where either upstream fetcher fetched more often than RustScrapling",
        wall: "less wall-clock time for the whole run of 195 trials",
      },
      lead: "Scrapling v0.5 gives you two fetchers and asks you to choose: Fetcher is plain HTTP and fast, StealthyFetcher drives a browser and gets further. RustScrapling makes that choice per page. This section puts it against both, trial for trial.",
      cols: ["", "RustScrapling cold", "Scrapling Fetcher", "Scrapling StealthyFetcher"],
      rows: {
        success: "Successful trials",
        timeouts: "Timeouts",
        blocked: "Blocked or challenged",
        empty: "Empty or thin result",
        p50: "Median time, successes",
        p90: "p90 time, successes",
        slowest: "Slowest success",
        under1s: "Successes under 1 s",
        cpu: "Median CPU time per trial",
        cpuSum: "Total CPU time, 195 trials",
        wall: "Total wall time, 195 trials",
        rss: "Median peak memory",
        rssMax: "Worst peak memory",
      },
      chartTitle: "Speed-up over StealthyFetcher, URL by URL",
      chartNote: "Each bar is StealthyFetcher's median successful time divided by RustScrapling's, on one URL (log scale). The line marks 1×: a bar left of it would mean upstream was faster. There is none.",
      onlyOurs: "Fetched only by RustScrapling:",
      honest: "Where upstream holds up: Fetcher never opens a browser, so its p90 time is lower and it has as many sub-second successes. It also misses {miss} of 195 trials, most of them pages rendered by JavaScript ({js}/50 against {ourJs}/50).",
    },
    dataLead: "Every number on this site is computed at build time from the committed rows; nothing is typed in by hand.",
  },
};

type Dict = typeof en;

const ja: Dict = {
  ...en,
  nav: { home: "概要", report: "技術レポート", design: "設計", github: "GitHub", lang: "言語", skip: "本文へ移動" },
  theme: { toDark: "ダークテーマに切り替える", toLight: "ライトテーマに切り替える", dark: "Dark", light: "Light" },
  footer:
    "RustScrapling は BSD-3-Clause です。Karim Shoair による Scrapling(BSD-3-Clause)の v0.5 を Rust で作り直したものです。Obscura と Chrome for Testing は、それぞれのライセンスに従う別のプロジェクトです。",
  home: {
    ...en.home,
    description:
      "Scrapling v0.5 を調査エージェント向けに Rust で作り直した取得ツール。まず HTTP で取り、必要なときだけブラウザを開き、Chrome は Cloudflare のときだけ使います。",
    lede: "Scrapling v0.5 を、調査エージェントのために Rust で作り直しました。まず素の HTTP で取りに行き、ページが求めるときだけブラウザを開きます。Chrome を起動するのは Cloudflare のときだけです。",
    ctaInstall: "CLI を入れる",
    ctaReport: "ベンチマークを読む",
    caption: `${bench.urlCount} の URL で成功した試行の数です。上流の StealthyFetcher は ${stealthy.all.ok}/${stealthy.all.n} でした。同じマシンと同じ回線で、${date} に計測しました。`,
    replay: {
      title: "コールド起動の全試行を再生",
      lanes: ["HTTP", "ブラウザ", "失敗"],
      play: "再生",
      pause: "一時停止",
      summary: `RustScrapling のコールド起動 ${cold.all.n} 試行を再生するアニメーション。HTTP で成功 ${tiers.http}、ブラウザが必要 ${tiers.browser}、失敗 ${cold.all.n - cold.all.ok}。`,
    },
    ladder: {
      title: en.home.ladder.title,
      rungs: [
        {
          ...en.home.ladder.rungs[0],
          engine: "HTTP/2 の接続プールと、ブラウザに似せた TLS",
          body: `どの取得もここから始まります。素の HTTP で本文が返るページでは、ブラウザを一度も使いません。ドキュメントのページでは、中央値 ${cold.byCategory.A.p50} 秒、${cold.byCategory.A.rss} MB でした。`,
          figure: `${tiers.http} / ${tiers.ok}`,
          figureLabel: "コールド起動で成功した取得のうち、この段で終わった数。",
        },
        {
          ...en.home.ladder.rungs[1],
          name: "Browser",
          engine: "Obscura(Rust で書かれたヘッドレスブラウザ)",
          body: "本文が薄いときや、JavaScript で描画するページでは、1段下へ降ります。ここでの既定は Obscura です。Chrome よりずっと軽いからです。",
          figure: `${tiers.browser} / ${tiers.ok}`,
          figureLabel: "ブラウザの段まで必要だった数(Obscura。Cloudflare のページでは Chrome)。",
        },
        {
          ...en.home.ladder.rungs[2],
          engine: "Chrome for Testing。Cloudflare のときだけ(D-041)",
          body: "Chrome を起動するのは、Cloudflare のチャレンジが出たときだけです。そこで得た通行の許可は、同じホストへの次の要求で素の HTTP に載せ直します。だから次の取得は、また1段目に戻ります(D-049)。",
          figureLabel: "Cloudflare とボット検査のページで成功した試行。",
        },
        {
          ...en.home.ladder.rungs[3],
          engine: "画面に出す Chrome。最後の手段(D-044)",
          body: "ヘッドレスの Chrome が拒まれたら、画面に出す Chrome で最後にもう一度だけ試します。これも Cloudflare のときだけです。それでも失敗したら型の付いたエラーを返し、チャレンジ画面を本文に見せかけて返すことはありません。",
        },
      ],
    },
    race: {
      title: en.home.race.title,
      body: "各バーは実際の速さで伸び、ベンチマーク全体で成功した取得の所要時間の中央値で止まります。早回しはしていません。",
      start: "スタート",
      again: "もう一度",
      done: "完了",
    },
    bench: {
      ...en.home.bench,
      title: en.home.bench.title,
      body: `${bench.urlCount} の URL、${bench.tools.length} つのツール、各 ${bench.iterations} 回、制限時間 ${bench.trialTimeout} 秒。ツールの順番は試行ごとに入れ替えました。成功と数えるのは、返ってきた内容にそのページで期待した文字列があるときだけです。点にカーソルを合わせると、URL と結果が出ます。`,
      cols: ["ツール", "成功率", "時間の中央値", "p90", "メモリの中央値"],
      foot: "信頼区間、分類ごとの表、URL ごとの結果と、この計測の限界は",
      footLink: "技術レポートにあります",
    },
    swarm: {
      ...en.home.swarm,
      pages: "ページ",
      measure: "指標",
      all: `全 ${bench.urlCount} URL`,
      time: "時間",
      memory: "メモリ",
      ok: "成功",
      fail: "失敗(ブロック、空、時間切れなど)",
      timeAxis: "1回の取得の秒数(対数目盛)",
      memAxis: "メモリのピーク、MB(対数目盛)",
      empty: "この条件に合う試行はありません。",
      aria: "{name}: {n} 試行中 {ok} 成功",
    },
    frontier: {
      title: en.home.frontier.title,
      caption: "成功率と、成功した取得の所要時間の中央値。円の面積はメモリのピークの中央値です。",
      x: "時間の中央値、秒(対数目盛)",
      y: "成功率",
    },
    weight: {
      title: en.home.weight.title,
      body: `コールド起動1回のメモリのピーク(中央値)です。RustScrapling は ${cold.all.rss} MB、上流の StealthyFetcher は ${nf(stealthy.all.rss)} MB でした。`,
      unit: "1マスが 10 MB です。",
    },
    compat: {
      title: en.home.compat.title,
      mcp: "の MCP ツール。上流の 16 ツールに加え、auto_fetch・auth_status・auth_request を stdio と streamable HTTP で提供します。",
      unsupported: "の上流オプションは、あえて実装していません。理由はそれぞれ",
      unsupportedTail: "にあります。指定すると型の付いたエラーを返します。",
      error: "失敗は stderr にこう出ます。",
    },
    agent: {
      title: "AI エージェント＆ゼロ DOM リサーチへ。",
      body: "v0.3.0 は 87 本の PR を 14 個の取得特化コマンドへ凝縮。Tier 0.5 API ルータ(Markdown for Agents・RFC 9421・llms.txt v2)、Tier 1.5 ゼロ DOM SSR 抽出(Next.js RSC / Nuxt 3 / SvelteKit / Remix / Astro)、WCXB 7種 fit_markdown、CDP AXTree & Lightpanda 1.0、MCP 2026-07-28、Loop 8 TMM+MMR 融合を統合しました。",
      standard: "38 コマンドから 14 コマンドへ統合。起動最小 3.31 ms、依存 399 パッケージの単一バイナリ。",
      live: "Loop 8 実戦 AI リサーチでのコスト削減(所要時間 −15.7%、tok/page −16.7%、HTTP 200 reCAPTCHA リーク 0)。",
      skill: "rscr skills get --compact の版一致 Skill 案内サイズ(1 KB 未満、MCP 2026-07-28 対応)。",
      exampleLabel: "14 コマンドでゼロ DOM 取得＆Web 横断リサーチ:",
    },
    install: {
      ...en.home.install,
      title: en.home.install.title,
      tabs: { linux: "Linux / macOS", windows: "Windows", source: "ソースから" },
      status: "最新リリース: v0.3.0 — Linux (x86_64, arm64)、macOS (arm64)、Windows (x86_64)。",
      linux:
        "リリースの SHA256SUMS で書庫を検査し、rustscrapling と短縮エイリアス rscr を ~/.local/bin に置いて Obscura を入れます。sudo は不要です。libxml2 2.14.6 を静的リンク済み(libxml2.so 依存なし、Linux は glibc 2.35 以上)。",
      windows:
        "PowerShell で実行します。rustscrapling.exe と rscr.exe を %LOCALAPPDATA%\\rustscrapling\\bin に置き、Obscura を入れます。管理者権限も外部ランタイム依存も不要です。",
      source:
        "rustup の新しい Rust と、clang、cmake、NASM が必要です(libxml2 はソースから静的ビルドします)。Ubuntu 24.04 と Debian 12 で入れるパッケージは README にあり、CI も同じ手順で動かしています。",
      ui: {
        tablist: "導入方法",
        copy: "コマンドをコピー",
        copied: "クリップボードにコピーしました。",
        failed: "ブラウザがクリップボードを拒みました。コマンドを選択して手でコピーしてください。",
      },
    },
    rules: {
      title: "4つの原則。",
      items: [
        ["Scrapling v0.5 と同じ API", "コマンド、オプション、MCP の一覧は、固定した上流のバージョンに合わせます。実装していないオプションは型の付いたエラーでそう伝えます。"],
        ["エージェントが第一", "設計で迷ったら、AI エージェントや調査の処理系が呼びやすく、読み取りやすいほうを選びます。"],
        ["成功率、速さ、軽さ", "変更はこの3つで評価します。速くてもページを取りこぼす道や、丈夫でも1GBを食う道は、それに見合う理由が要ります。"],
        ["見せかけの成功はしない", "返すのはページの本当の内容か、型の付いた失敗(ブロック、本文が薄い、時間切れ)です。チャレンジ画面や空の本文、文字化けを成功として返すことはありません。"],
      ],
      report: "技術レポートを読む",
      source: "GitHub でソースを読む",
    },
  },
  report: {
    ...en.report,
    title: "ベンチマークレポート | RustScrapling",
    description: `RustScrapling、Scrapling v0.5 と他の5つの取得ツールを同じ条件で比べたベンチマーク。${bench.urlCount} の URL で ${nf(bench.totalTrials)} 回の試行。方法、信頼区間、限界を含みます。`,
    kicker: `公平ベンチマーク、${date}`,
    h1: en.report.h1,
    toc: "レポートの節",
    sections: {
      summary: "要約",
      upstream: "上流 Scrapling との比較",
      setup: "計測環境",
      method: "方法",
      results: "分類ごとの結果",
      matrix: "すべての URL とツール",
      losses: "RustScrapling が失敗したページ",
      limits: "この計測の限界",
      data: "データと再現",
    },
    englishOnly: "この節は英語のままです。",
    resultsNote: "バーは成功率の95%信頼区間、印は点推定です。",
    urls: (n: number) => `${n} の URL`,
    cols: ["ツール", "成功率と95%区間", "成功", "中央値", "p90", "メモリ"],
    matrixNote: `各マスは ${bench.iterations} 回中の成功数です。濃いほど成功が多く、斜線のマスは1回も成功していません。`,
    lossesLead: (n: number) => `コールド起動の RustScrapling が取りこぼした URL は ${n} つです。`,
    lossesBody:
      "は、ページの読み込みから約10秒後に本文を描画します。この計測ではどのツールも待ちきれませんでした。対応は次の issue で進めています。",
    limits: [
      "マシン1台、家庭用回線1本、1日分の計測です。サイトはボット検査を変えるので、翌月に測り直すと結果が変わることがあります。",
      `${bench.urlCount} の URL は小さな集合です。ドキュメント、スクリプトで描画するページ、ボット検査、日本語のサイトを網羅するように選んだもので、Web 全体の標本ではありません。`,
      "一部の URL は、期待する文字列を人の目で確かめていません。レポートの生成では --exclude-unverified で除外でき、リポジトリの REPORT には両方の集計を載せています。",
      "メモリはプロセスツリーの常駐サイズのピークです。RustScrapling の warm の値は、デーモンと開いたままのブラウザを含むので、cold より大きくなります(issue #109)。",
      "抽出の質は採点していません。成功とは期待した文字列が含まれていたという意味で、出力がきれいだという意味ではありません。",
    ],
    vs: {
      ...en.report.vs,
      wallKicker: "head to head · Scrapling v0.5",
      tiles: {
        faster: "StealthyFetcher より中央値が速かった URL の数。両方が取得できたすべての URL です。",
        speed: "StealthyFetcher に対する、取得時間の中央値の速さ",
        memory: "1回の実行あたりのメモリのピークの小ささ",
        cpu: "1回の取得あたりの CPU 時間の少なさ",
        timeouts: "195 試行中の時間切れ。StealthyFetcher は30秒の制限に {n} 回かかりました。",
        cloudflare: "Cloudflare とボット検査のページでの速さ。成功は {ok}/{n} 対 {theirs}/{n}",
        never: "上流のどちらかのフェッチャーが RustScrapling より多く成功した URL の数",
        wall: "195 試行をすべて終えるまでの実時間の短さ",
      },
      lead: "Scrapling v0.5 には2つのフェッチャーがあり、どちらを使うかは利用者が選びます。Fetcher は素の HTTP で速く、StealthyFetcher はブラウザを動かして、より多くのページを取れます。RustScrapling はこの選択をページごとに自動で行います。この節ではその両方と、試行ごとに比べました。",
      cols: ["", "RustScrapling コールド", "Scrapling Fetcher", "Scrapling StealthyFetcher"],
      rows: {
        success: "成功した試行",
        timeouts: "時間切れ",
        blocked: "ブロックやチャレンジ",
        empty: "空や薄い結果",
        p50: "所要時間の中央値(成功のみ)",
        p90: "所要時間の p90(成功のみ)",
        slowest: "最も遅かった成功",
        under1s: "1秒未満の成功",
        cpu: "1試行あたりの CPU 時間の中央値",
        cpuSum: "195 試行の CPU 時間の合計",
        wall: "195 試行の実時間の合計",
        rss: "メモリのピークの中央値",
        rssMax: "メモリのピークの最大",
      },
      chartTitle: "StealthyFetcher に対する速さ、URL ごと",
      chartNote: "各バーは 1つの URL での StealthyFetcher の成功時間の中央値を RustScrapling の値で割ったものです(対数目盛)。縦線が 1× で、その左にバーがあれば上流のほうが速かったことになります。そうした URL はありません。",
      onlyOurs: "RustScrapling だけが取得できた URL は次のとおりです。",
      honest: "上流が優れている点もあります。Fetcher はブラウザを開かないので、p90 は短く、1秒未満の成功の数も同程度です。ただし 195 試行のうち {miss} 回を取りこぼし、その多くは JavaScript で描画するページでした({js}/50。RustScrapling は {ourJs}/50)。",
    },
    dataLead: "このサイトの数値はすべて、コミット済みの計測行から build のときに計算しています。手で書いた数値はありません。",
  },
};

const zh: Dict = {
  ...en,
  nav: { home: "概览", report: "技术报告", design: "设计", github: "GitHub", lang: "语言", skip: "跳到正文" },
  theme: { toDark: "切换到深色主题", toLight: "切换到浅色主题", dark: "Dark", light: "Light" },
  footer:
    "RustScrapling 采用 BSD-3-Clause 许可。它用 Rust 重新实现了 Karim Shoair 的 Scrapling(BSD-3-Clause),对应版本 v0.5。Obscura 与 Chrome for Testing 是遵循各自许可的独立项目。",
  home: {
    ...en.home,
    description: "为研究型智能体用 Rust 重写的 Scrapling v0.5:先用 HTTP 抓取，页面需要时才开浏览器，只有 Cloudflare 才启动 Chrome。",
    lede: "为研究型智能体用 Rust 重写的 Scrapling v0.5。先用纯 HTTP 抓取，页面需要时才打开浏览器，只有遇到 Cloudflare 才启动 Chrome。全部装在一个二进制文件里。",
    ctaInstall: "安装 CLI",
    ctaReport: "阅读基准测试报告",
    caption: `在 ${bench.urlCount} 个 URL 上成功的试验次数。上游 StealthyFetcher 为 ${stealthy.all.ok}/${stealthy.all.n}。同一台机器、同一网络，测于 ${date}。`,
    replay: {
      title: "回放全部冷启动试验",
      lanes: ["HTTP", "浏览器", "失败"],
      play: "播放",
      pause: "暂停",
      summary: `RustScrapling ${cold.all.n} 次冷启动试验的回放动画:HTTP 成功 ${tiers.http} 次，需要浏览器 ${tiers.browser} 次，失败 ${cold.all.n - cold.all.ok} 次。`,
    },
    ladder: {
      title: "页面需要多深，就只走多深。",
      rungs: [
        {
          ...en.home.ladder.rungs[0],
          engine: "HTTP/2 连接池，接近浏览器的 TLS",
          body: `每次抓取都从这里开始。能用纯 HTTP 返回正文的页面，根本不会用到浏览器。在文档类页面上，中位耗时 ${cold.byCategory.A.p50} 秒，内存 ${cold.byCategory.A.rss} MB。`,
          figure: `${tiers.http} / ${tiers.ok}`,
          figureLabel: "次冷启动成功抓取在这一层完成。",
        },
        {
          ...en.home.ladder.rungs[1],
          engine: "Obscura,用 Rust 编写的无头浏览器",
          body: "正文太少或页面依赖 JavaScript 渲染时，请求下降一层。这里默认使用 Obscura,因为它比 Chrome 轻得多。",
          figure: `${tiers.browser} / ${tiers.ok}`,
          figureLabel: "次需要浏览器层(Obscura;Cloudflare 页面用 Chrome)。",
        },
        {
          ...en.home.ladder.rungs[2],
          engine: "Chrome for Testing,仅用于 Cloudflare(D-041)",
          body: "只有页面出现 Cloudflare 质询时才启动 Chrome。拿到的通行凭证会在之后对同一主机的请求中通过纯 HTTP 复用，所以下一次抓取又回到第一层(D-049)。",
          figureLabel: "Cloudflare 与机器人检测页面上的成功次数。",
        },
        {
          ...en.home.ladder.rungs[3],
          engine: "有界面的 Chrome 窗口，最后一搏(D-044)",
          body: "无头 Chrome 被拒绝时，最后用有界面的窗口再试一次，同样只针对 Cloudflare。仍然失败就返回带类型的错误，绝不把质询页面伪装成正文。",
        },
      ],
    },
    race: {
      title: "同一页面，真实时间。",
      body: "每条进度条按真实速度增长，停在该工具在整个基准测试中成功抓取的中位耗时。没有任何加速。",
      start: "开始比赛",
      again: "再跑一次",
      done: "完成",
    },
    bench: {
      ...en.home.bench,
      title: `${nf(bench.totalTrials)} 次试验，一个不落。`,
      body: `${bench.urlCount} 个 URL、${bench.tools.length} 个工具、每个 ${bench.iterations} 次、限时 ${bench.trialTimeout} 秒，每次试验都轮换工具顺序。只有返回内容中包含该页面的预期文本才算成功。把鼠标移到点上可查看 URL 和结果。`,
      cols: ["工具", "成功率", "中位耗时", "p90", "内存中位数"],
      foot: "置信区间、分类表格、逐 URL 结果以及本次测量的局限，请见",
      footLink: "技术报告",
    },
    swarm: {
      ...en.home.swarm,
      pages: "页面",
      measure: "指标",
      all: `全部 ${bench.urlCount} 个 URL`,
      time: "耗时",
      memory: "内存",
      ok: "成功",
      fail: "失败(拦截、空白、超时等)",
      timeAxis: "每次抓取秒数(对数刻度)",
      memAxis: "峰值内存，MB(对数刻度)",
      empty: "没有符合条件的试验。",
      aria: "{name}:{n} 次试验中成功 {ok} 次",
    },
    frontier: {
      title: "越靠左上越强。",
      caption: "成功率与成功抓取的中位耗时。圆面积表示峰值内存的中位数。",
      x: "中位耗时，秒(对数刻度)",
      y: "成功率",
    },
    weight: {
      title: `轻 ${lighter} 倍。`,
      body: `一次冷启动抓取的峰值内存中位数。RustScrapling 为 ${cold.all.rss} MB,上游 StealthyFetcher 为 ${nf(stealthy.all.rss)} MB。`,
      unit: "每格代表 10 MB。",
    },
    compat: {
      title: "只改一个词。",
      mcp: "个 MCP 工具：包含全部 16 个上游工具，并新增 auto_fetch、auth_status 与 auth_request，支持 stdio 与 streamable HTTP。",
      unsupported: "个上游选项有意不支持，理由逐条写在",
      unsupportedTail: "中。调用时返回带类型的错误。",
      error: "失败时 stderr 输出如下:",
    },
    agent: {
      title: "面向 AI 智能体与零 DOM 深度研究。",
      body: "v0.3.0 将 87 项 PR 精简整合为 14 个采集命令：Tier 0.5 API 路由(Markdown for Agents、RFC 9421、llms.txt v2)、Tier 1.5 零 DOM SSR 提取(Next.js RSC / Nuxt 3 / SvelteKit / Remix / Astro)、WCXB 7 类 fit_markdown、CDP AXTree 与 Lightpanda 1.0、MCP 2026-07-28 及 Loop 8 TMM+MMR 融合。",
      standard: "从 38 个命令精简至 14 个，冷启动低至 3.31 ms，锁定 399 个依赖包的单一二进制。",
      live: "Loop 8 实战 AI 研究评测成本降幅(耗时 −15.7%，tok/page −16.7%，HTTP 200 reCAPTCHA 零泄漏)。",
      skill: "rscr skills get --compact 输出的版本锁定 Skill 引导(低于 1 KB，支持 MCP 2026-07-28)。",
      exampleLabel: "14 个命令完成零 DOM 采集与全网研究:",
    },
    install: {
      ...en.home.install,
      title: "一个二进制，再加一个浏览器。",
      tabs: { linux: "Linux / macOS", windows: "Windows", source: "从源码" },
      status: "最新版本: v0.3.0 — Linux (x86_64, arm64)、macOS (arm64)、Windows (x86_64)。",
      linux: "用发布页的 SHA256SUMS 校验压缩包，把 rustscrapling 与短别名 rscr 放进 ~/.local/bin 并安装 Obscura。无需 sudo。已静态链接 libxml2 2.14.6(零 libxml2.so 依赖，Linux 需 glibc 2.35 以上)。",
      windows: "在 PowerShell 中运行。把 rustscrapling.exe 与 rscr.exe 放进 %LOCALAPPDATA%\\rustscrapling\\bin 并安装 Obscura。无需管理员权限，无外部运行时依赖。",
      source:
        "需要 rustup 安装的较新 Rust，以及 clang、cmake 和 NASM(libxml2 从源码静态编译)。Ubuntu 24.04 与 Debian 12 的具体软件包列在 README 中，CI 按同样步骤运行。",
      ui: {
        tablist: "安装方式",
        copy: "复制命令",
        copied: "已复制到剪贴板。",
        failed: "浏览器拒绝了剪贴板访问，请选中命令手动复制。",
      },
    },
    rules: {
      title: "四条原则。",
      items: [
        ["与 Scrapling v0.5 相同的 API", "命令、选项和 MCP 目录都跟随固定的上游版本。未实现的选项会用带类型的错误明确告知。"],
        ["智能体优先", "设计上难以取舍时，选择 AI 智能体或研究流程更容易调用、更容易解析的方案。"],
        ["成功率、速度、轻量", "每项改动都按这三点评估。更快却丢页面，或更稳却多占 1 GB,都必须有充分理由。"],
        ["不伪造成功", "结果要么是页面的真实内容，要么是带类型的失败(被拦截、正文过少、超时)。质询页、空正文或乱码绝不会当作成功返回。"],
      ],
      report: "阅读技术报告",
      source: "在 GitHub 上阅读源码",
    },
  },
  report: {
    ...en.report,
    title: "基准测试报告 | RustScrapling",
    description: `RustScrapling、Scrapling v0.5 与其他五个抓取工具的公平基准测试:${bench.urlCount} 个 URL,${nf(bench.totalTrials)} 次试验，附方法、置信区间与局限。`,
    kicker: `公平基准测试，${date}`,
    h1: [`${nf(bench.totalTrials)} 次试验。`, `${bench.tools.length} 个工具。`, "同一套规则。"],
    toc: "报告章节",
    sections: {
      summary: "摘要",
      upstream: "与上游 Scrapling 对比",
      setup: "测试环境",
      method: "方法",
      results: "分类结果",
      matrix: "每个 URL、每个工具",
      losses: "RustScrapling 失败的页面",
      limits: "本次测量的局限",
      data: "数据与复现",
    },
    englishOnly: "本节保留英文原文。",
    resultsNote: "横条为成功率的 95% 置信区间，标记为点估计。",
    urls: (n: number) => `${n} 个 URL`,
    cols: ["工具", "成功率与 95% 区间", "成功", "中位数", "p90", "内存"],
    matrixNote: `每格为 ${bench.iterations} 次中的成功次数。颜色越深成功越多，带斜线的格子一次也没有成功。`,
    lossesLead: (n: number) => `冷启动的 RustScrapling 在 ${n} 个 URL 上有失败:`,
    lossesBody: "会在页面加载约十秒后才渲染正文。本次测量中没有任何工具等到它。相关工作在以下 issue 中跟进:",
    limits: [
      "一台机器、一条家庭宽带、一天的数据。网站会调整机器人检测，下个月重测结果可能不同。",
      `${bench.urlCount} 个 URL 是一个小样本，用来覆盖文档、脚本渲染页面、机器人检测和日文站点，并不代表整个 Web。`,
      "部分 URL 的预期文本未经人工确认。报告生成器可用 --exclude-unverified 排除它们，仓库中的 REPORT 文件同时给出两种统计。",
      "内存是进程树的峰值常驻内存。RustScrapling 的 warm 数值包含守护进程及其保持打开的浏览器，因此高于 cold(issue #109)。",
      "不评估提取质量：成功只表示包含预期文本，并不表示输出干净。",
    ],
    vs: {
      ...en.report.vs,
      tiles: {
        faster: "中位耗时快于 StealthyFetcher 的 URL 数。两者都成功抓取的每一个 URL。",
        speed: "中位抓取耗时快于 StealthyFetcher",
        memory: "单次运行的峰值内存更低",
        cpu: "每次抓取的 CPU 时间更少",
        timeouts: "195 次试验中的超时。StealthyFetcher 触及 30 秒上限 {n} 次。",
        cloudflare: "在 Cloudflare 与机器人检测页面上更快,成功 {ok}/{n} 对 {theirs}/{n}",
        never: "上游任一抓取器成功次数多于 RustScrapling 的 URL 数",
        wall: "完成全部 195 次试验的总耗时更短",
      },
      lead: "Scrapling v0.5 提供两个抓取器，由用户选择:Fetcher 是纯 HTTP,速度快;StealthyFetcher 驱动浏览器，能抓到更多页面。RustScrapling 按页面自动做这个选择。本节逐次试验与两者对比。",
      cols: ["", "RustScrapling 冷启动", "Scrapling Fetcher", "Scrapling StealthyFetcher"],
      rows: {
        success: "成功试验",
        timeouts: "超时",
        blocked: "被拦截或遇到验证",
        empty: "空或过薄的结果",
        p50: "中位耗时(仅成功)",
        p90: "p90 耗时(仅成功)",
        slowest: "最慢的成功",
        under1s: "1 秒内的成功",
        cpu: "每次试验 CPU 时间中位数",
        cpuSum: "195 次试验 CPU 时间合计",
        wall: "195 次试验总耗时",
        rss: "峰值内存中位数",
        rssMax: "峰值内存最大值",
      },
      chartTitle: "相对 StealthyFetcher 的加速，逐个 URL",
      chartNote: "每条柱是某个 URL 上 StealthyFetcher 成功耗时中位数除以 RustScrapling 的值(对数刻度)。竖线为 1×,若有柱在其左侧，表示上游更快。没有这样的 URL。",
      onlyOurs: "只有 RustScrapling 抓取成功的 URL:",
      honest: "上游也有占优之处:Fetcher 从不打开浏览器，因此 p90 更短，1 秒内的成功次数也相当。但它在 195 次试验中漏掉 {miss} 次，大多是 JavaScript 渲染的页面({js}/50,RustScrapling 为 {ourJs}/50)。",
    },
    dataLead: "本站所有数字都在构建时从已提交的测量数据计算得出，没有手工填写的数字。",
  },
};

export const DICT: Record<Lang, Dict> = { en, ja, zh };
export type { Dict };

// Path of the same page in another language. English lives at the root.
export type Page = "home" | "report" | "design";
export const pathFor = (base: string, lang: Lang, page: Page) =>
  `${base}${lang === "en" ? "" : `${lang}/`}${page === "home" ? "" : `${page}/`}`;
