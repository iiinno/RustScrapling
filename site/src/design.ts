// Content of the design page: the principles from docs/PRINCIPLES.md and a
// selection of decision records from docs/DECISIONS.md. Every measured figure
// here is quoted from the decision record it cites.
import type { Lang } from "./i18n";

export interface Decision {
  id: string;
  title: string;
  why: string;
  what: string;
  effect?: string;
}

interface DesignCopy {
  title: string;
  description: string;
  kicker: string;
  h1: string;
  lede: string;
  goalLabel: string;
  goal: string;
  principlesTitle: string;
  principles: [string, string][];
  archTitle: string;
  archNote: string;
  arch: { layer: string; items: [string, string][] }[];
  decisionsTitle: string;
  decisionsNote: string;
  labels: { why: string; what: string; effect: string; record: string };
  decisions: Decision[];
  openTitle: string;
  openNote: string;
  open: string[];
  mediaTitle: string;
  mediaNote: string;
  download: string;
  mediaAlt: [perf: string, overview: string, h2h: string];
}

const en: DesignCopy = {
  title: "Design | RustScrapling",
  description:
    "Why RustScrapling is built the way it is: its principles, the decisions behind the fetch ladder, and the questions still open.",
  kicker: "design",
  h1: "Why it is built this way.",
  lede: "RustScrapling keeps a written record of every design decision, with the problem, the choice and the measurement behind it. This page is the short version: the principles, the decisions that shape the ladder, and what is still undecided.",
  goalLabel: "The goal",
  goal: "Outperform upstream Scrapling outright, and stand above every other fetch tool.",
  principlesTitle: "Five principles.",
  principles: [
    [
      "Keep upstream's API",
      "Compatibility with Scrapling v0.5 is kept all the way to the API. Keeping only the CLI and the output contract, or dropping compatibility, was considered and rejected.",
    ],
    [
      "Agents are the main users",
      "When a design question is close, the answer is whatever an AI agent or a research pipeline finds easier to call and to parse.",
    ],
    [
      "Success rate, speed, lightness",
      "The complaints about tools of this kind come down to these three, so every change is judged on them.",
    ],
    [
      "Obscura by default, Chrome only for Cloudflare",
      "Obscura, a browser written in Rust, replaces Chrome for everything Chrome does in Scrapling except one thing it cannot do: pass Cloudflare. That one path uses Chrome, as upstream does, and is optimised to the limit.",
    ],
    [
      "No fake success",
      "A result is the page's real content or a typed failure: blocked, thin, timeout. An unimplemented option returns a typed error.",
    ],
  ],
  archTitle: "Eleven crates, one binary.",
  archNote: "Each layer is its own crate, so a pipeline can link only what it needs.",
  arch: [
    {
      layer: "Interfaces",
      items: [
        ["cli", "The rustscrapling / rscr command: upstream CLI plus research, --outline, --query, --stdin"],
        ["mcp", "MCP server, 19 tools (16 upstream + auto_fetch, auth_status, auth_request), stdio or streamable HTTP"],
        ["daemon", "Keeps sessions and learns which rung each host needs"],
      ],
    },
    {
      layer: "Orchestration",
      items: [
        ["fetch", "The ladder: HTTP, browser, headed, with clearance reuse"],
        ["spider", "Bounded, resumable crawler driven by a TOML spec"],
      ],
    },
    {
      layer: "Tiers",
      items: [
        ["http", "HTTP/2 client with browser TLS impersonation and DoH"],
        ["browser", "CDP driven directly: Obscura, Chrome for Testing"],
      ],
    },
    {
      layer: "Content",
      items: [
        ["dom", "HTML parsing and the DOM tree"],
        ["select", "CSS and XPath selection"],
        ["adaptive", "Relocates saved elements after a page changes"],
        ["extract", "Main text, Markdown and article extraction"],
      ],
    },
  ],
  decisionsTitle: "Nine decisions that shaped it.",
  decisionsNote: "Selected from the decision log. Each one links to its full record, with the tests and measurements.",
  labels: { why: "Problem", what: "Decision", effect: "Effect", record: "Full record" },
  decisions: [
    {
      id: "D-007",
      title: "Drive the browser without Runtime.enable",
      why: "Common CDP libraries enable the Runtime domain on every page, and bot checks can see it (the runtimeEnableLeak test).",
      what: "RustScrapling speaks CDP directly and only reads the replies to Runtime.evaluate. The Runtime domain is never enabled, even when you evaluate a script yourself.",
      effect: "One detection signal that a wrapper around Chrome cannot hide is simply not there.",
    },
    {
      id: "D-041",
      title: "Chrome is for Cloudflare only",
      why: "Obscura cannot pass a Cloudflare challenge. On those pages it ran its solver for 30 seconds and timed out (issue #37).",
      what: "Once a page is known to be Cloudflare, the ladder skips Obscura and goes straight to Chrome. Every other page stays on Obscura.",
      effect: "40 of 40 trials on the Cloudflare and bot-check pages succeeded in the benchmark.",
    },
    {
      id: "D-044",
      title: "A visible window only after a challenge",
      why: "A headed Chrome window is the slowest and heaviest rung.",
      what: "The automatic ladder climbs to it only after it has seen a Cloudflare challenge, never because a page was thin or slow.",
    },
    {
      id: "D-048",
      title: "Thin is judged on the main content",
      why: "Menus and footers made empty app pages look rendered, so note.com and mercari came back with no body.",
      what: "Whether a page is thin is measured on the main content that would be returned, and the browser waits until that content appears.",
      effect: "note.com returned 1,906 characters of body and mercari 454. Both had failed before.",
    },
    {
      id: "D-049",
      title: "Reuse the Cloudflare clearance over HTTP",
      why: "Solving a challenge in Chrome on every request costs seconds and hundreds of megabytes.",
      what: "After Chrome passes a challenge, its cf_clearance cookie is replayed by the HTTP client together with Chrome's exact user agent.",
      effect: "The next request to that host is back on rung one. With a different user agent, the same site answered 403.",
    },
    {
      id: "D-050",
      title: "The daemon forgets on a schedule",
      why: "A host that once needed a browser may not need one later (issue #42).",
      what: "The daemon remembers which rung worked for each host, but retries plain HTTP after a restart and every ten minutes.",
      effect: "On production data, reddit moved from the browser rung back to HTTP, at 1.1 seconds.",
    },
    {
      id: "D-047",
      title: "A pool of browsers, recycled by memory",
      why: "A single browser serialises an agent's parallel calls, and a long-lived browser keeps growing.",
      what: "The browser rung runs a pool of processes. A browser whose memory passes a limit is replaced between requests.",
    },
    {
      id: "D-027",
      title: "The internal network stays closed",
      why: "Agents pass on URLs they found on the web. A redirect, an iframe or a page's own fetch() could reach 127.0.0.1.",
      what: "All browser traffic goes through an inspecting loopback proxy that resolves each host once and pins it. RUSTSCRAPLING_PUBLIC_ONLY limits the CLI and the daemon to public addresses (D-042).",
      effect: "Redirects, sub-resources and DNS rebinding are covered on both Obscura and Chrome.",
    },
    {
      id: "D-060",
      title: "LimitBreak is a switch, not a fork",
      why: "Proxy rotation, per-site playbooks and challenge hooks are useful, but they should not weigh on the default.",
      what: "They ship in the same binary. Playbooks, proxy rotation and the low-load, reliability and research profiles work for everyone. Only the speed profile, which ignores robots.txt, and challenge hooks need --limitbreak (D-062).",
      effect: "Switched off, the build measured the same as one without it: a median of 11.9 ms and 20.7 MB.",
    },
  ],
  openTitle: "Still open.",
  openNote: "These were proposed and have not been decided. They are listed so nobody mistakes them for the current design.",
  open: [
    "Replace the ladder with one decision maker that picks the next step from the page's state, the host's history and the remaining budget.",
    "Make the daemon the core and the CLI its front end.",
    "Return both the extracted main content and the whole page, and let the caller choose (issue #39).",
    "Split extensions into data (playbooks, profiles) and code (proxies, challenge solvers) (issue #47).",
    "Use a fixed evaluation set, grown from the 50-URL comparison, as the yardstick for every improvement.",
  ],
  mediaTitle: "Images to share.",
  mediaNote: "Sized 1600 × 900 for posts. Every number comes from the same benchmark rows as this site.",
  download: "Download PNG",
  mediaAlt: [
    "Performance card. On 195 cold trials RustScrapling fetched 97.4% of pages at a median 0.30 s and 38 MB, against StealthyFetcher at 87.2%, 8.07 s and 1,512 MB: 27 times faster and 40 times lighter.",
    "Overview card. The RustScrapling mascot and the fetch ladder: HTTP took 140 of 190 successes, the Obscura browser 50, and Chrome passed all 40 Cloudflare trials.",
    "Head-to-head card. Against upstream StealthyFetcher on the same trials: faster on 35 of 35 URLs both fetched, 27 times faster median fetch, 40 times less memory, 39 times less CPU, 8.5 times faster on Cloudflare pages, no timeouts, 5.3 times less total wall time.",
  ],
};

const ja: DesignCopy = {
  ...en,
  title: "設計 | RustScrapling",
  description: "RustScrapling をなぜこう作ったか。原則、取得の段を形作った決定、まだ決めていない点。",
  h1: en.h1,
  lede: "RustScrapling は設計の決定をすべて記録に残しています。どんな問題があり、何を選び、何を測ったかを書いています。このページはその要約です。原則、段の仕組みを形作った決定、まだ決めていない点をまとめました。",
  goalLabel: "目標",
  goal: "本家 Scrapling をはっきり上回り、ほかのどの取得ツールよりも上に立つこと。",
  principlesTitle: "5つの原則。",
  principles: [
    ["本家の API を守る", "Scrapling v0.5 との互換は API まで守ります。CLI と出力の契約だけを守る案や、互換を捨てる案は検討したうえで採りませんでした。"],
    ["主な利用者はエージェント", "設計で迷ったら、AI エージェントや調査の処理系が呼びやすく、読み取りやすいほうを選びます。"],
    ["取得率、速さ、軽さ", "この種のツールへの不満はこの3つに集約されます。だから変更はすべてこの3つで評価します。"],
    [
      "ブラウザは Obscura、Chrome は Cloudflare だけ",
      "Scrapling で Chrome が担う役割は、Rust 製のブラウザ Obscura が引き受けます。ただし Obscura では Cloudflare を越えられません。その経路だけは本家と同じく Chrome を使い、限界まで最適化します。",
    ],
    ["見せかけの成功はしない", "結果はページの本当の内容か、型の付いた失敗(ブロック、本文が薄い、時間切れ)のどちらかです。実装していないオプションは型の付いたエラーを返します。"],
  ],
  archTitle: en.archTitle,
  archNote: "層ごとに別のクレートなので、処理系は必要な部分だけを組み込めます。",
  arch: [
    {
      layer: "窓口",
      items: [
        ["cli", "rustscrapling / rscr コマンド。本家互換に加え research・--outline・--query・--stdin"],
        ["mcp", "MCP サーバー。19 のツール(上流 16 + auto_fetch・auth_status・auth_request)、stdio と streamable HTTP"],
        ["daemon", "セッションを保ち、ホストごとに必要な段を覚える"],
      ],
    },
    {
      layer: "制御",
      items: [
        ["fetch", "段の仕組み。HTTP、ブラウザ、画面つき。通行許可の再利用"],
        ["spider", "TOML の指定で動く、上限つきで再開できるクローラー"],
      ],
    },
    {
      layer: "段",
      items: [
        ["http", "ブラウザに似せた TLS と DoH を持つ HTTP/2 クライアント"],
        ["browser", "CDP を直接操作。Obscura と Chrome for Testing"],
      ],
    },
    {
      layer: "内容",
      items: [
        ["dom", "HTML の構文解析と DOM ツリー"],
        ["select", "CSS と XPath による選択"],
        ["adaptive", "ページが変わった後に、保存した要素を探し直す"],
        ["extract", "本文、Markdown、記事の抽出"],
      ],
    },
  ],
  decisionsTitle: en.decisionsTitle,
  decisionsNote: "決定の記録から選びました。それぞれ、試験と計測を含む全文の記録へつながっています。",
  labels: { why: "問題", what: "決定", effect: "効果", record: "記録の全文" },
  decisions: [
    {
      id: "D-007",
      title: "Runtime.enable を使わずにブラウザを動かす",
      why: "よく使われる CDP のライブラリは、どのページでも Runtime ドメインを有効にします。ボット検査はそれを見分けられます(runtimeEnableLeak の検査)。",
      what: "RustScrapling は CDP を直接話し、Runtime.evaluate の応答だけを読みます。利用者がスクリプトを評価するときも、Runtime ドメインは有効にしません。",
      effect: "Chrome を包むだけのツールでは外から隠せない検出の手がかりが、そもそも生じません。",
    },
    {
      id: "D-041",
      title: "Chrome は Cloudflare 専用にする",
      why: "Obscura は Cloudflare のチャレンジを越えられません。そうしたページでは解けないソルバを30秒回し、時間切れになっていました(issue #37)。",
      what: "Cloudflare と分かったページでは Obscura を飛ばし、直接 Chrome で取ります。それ以外のページは Obscura のままです。",
      effect: "ベンチマークでは Cloudflare とボット検査のページの40試行すべてで成功しました。",
    },
    {
      id: "D-044",
      title: "画面つきの Chrome はチャレンジを見たときだけ",
      why: "画面に出す Chrome はいちばん遅くて重い段です。",
      what: "自動の段上げでは、Cloudflare のチャレンジを見たときだけこの段へ進みます。本文が薄い、遅いといった理由では使いません。",
    },
    {
      id: "D-048",
      title: "薄いかどうかは本文で判断する",
      why: "メニューやフッターがあるだけで空のアプリ画面が描画済みに見え、note.com と mercari が本文なしで返っていました。",
      what: "ページが薄いかどうかは、返すことになる本文の量で測ります。ブラウザではその本文が現れるまで待ちます。",
      effect: "note.com は本文 1,906 字、mercari は 454 字を返すようになりました。どちらも以前は失敗していました。",
    },
    {
      id: "D-049",
      title: "Cloudflare の通行許可を HTTP で使い回す",
      why: "要求のたびに Chrome でチャレンジを解くと、数秒と数百 MB がかかります。",
      what: "Chrome がチャレンジを越えたら、その cf_clearance の Cookie を、Chrome とまったく同じ UA と一緒に HTTP クライアントで送り直します。",
      effect: "そのホストへの次の要求は1段目に戻ります。UA を変えると、同じサイトは 403 を返しました。",
    },
    {
      id: "D-050",
      title: "daemon は決まった間隔で忘れる",
      why: "一度ブラウザが必要だったホストでも、後には要らなくなることがあります(issue #42)。",
      what: "daemon はホストごとにどの段で取れたかを覚えます。ただし再起動の直後と10分ごとに、素の HTTP から試し直します。",
      effect: "本番のデータでは、reddit がブラウザの段から HTTP に戻り、1.1 秒で取れました。",
    },
    {
      id: "D-047",
      title: "ブラウザはプールにし、メモリで入れ替える",
      why: "ブラウザが1つだと、エージェントの並列の呼び出しが順番待ちになります。長く動くブラウザは太り続けます。",
      what: "ブラウザの段はプロセスのプールで動かします。メモリが上限を超えたブラウザは、要求の合間に入れ替えます。",
    },
    {
      id: "D-027",
      title: "内部ネットワークは閉じておく",
      why: "エージェントは Web で見つけた URL をそのまま渡します。リダイレクトや iframe、ページ自身の fetch() で 127.0.0.1 に届くおそれがありました。",
      what: "ブラウザの通信はすべて、検査つきのローカルのプロキシを通します。プロキシはホスト名を1回だけ解決して固定します。RUSTSCRAPLING_PUBLIC_ONLY を設定すると、CLI と daemon も公開アドレスにしか取りに行きません(D-042)。",
      effect: "リダイレクト、ページ内の読み込み、DNS リバインディングを、Obscura でも Chrome でも塞いでいます。",
    },
    {
      id: "D-060",
      title: "LimitBreak は分岐でなく切り替え",
      why: "proxy の巡回、サイトごとの手順書、チャレンジのフックは便利です。しかし既定の動作の負担にしたくありません。",
      what: "同じバイナリに入れています。サイトごとの手順書、proxy の巡回、low-load・reliability・research のプロファイルは標準で使えます。--limitbreak が要るのは、robots.txt を無視する speed と、チャレンジのフックだけです(D-062)。",
      effect: "無効のときは、LimitBreak を組み込まないビルドと同じ計測値でした(中央値 11.9 ms、20.7 MB)。",
    },
  ],
  openTitle: "まだ決めていないこと。",
  openNote: "提案はあるものの、採るかどうか決まっていません。今の設計と取り違えないように、ここに分けて載せています。",
  open: [
    "段を順に上る仕組みをやめ、ページの状態、ホストの履歴、残りの予算から次の手を選ぶ1つの判断器にする。",
    "daemon を本体にし、CLI をその窓口にする。",
    "抽出した本文とページ全体の両方を返し、使う側が選べるようにする(issue #39)。",
    "拡張をデータ(手順書、プロファイル)とコード(proxy、チャレンジの解決)に分ける(issue #47)。",
    "50 URL の比較を育てた固定の評価集合を、改善を判断する基準にする。",
  ],
  mediaTitle: "共有用の画像。",
  mediaNote: "投稿に合わせて 1600 × 900 で作りました。数値はすべて、このサイトと同じ計測データから出しています。",
  download: "PNG を保存",
  mediaAlt: [
    "性能の画像。195回のコールドの試行で、RustScrapling は取得率 97.4%、中央値 0.30 秒、38 MB でした。StealthyFetcher は 87.2%、8.07 秒、1,512 MB で、速さは27倍、軽さは40倍です。",
    "概要の画像。RustScrapling のマスコットと取得の段を示します。成功190件のうち HTTP が140件、Obscura のブラウザが50件を取り、Chrome は Cloudflare の40試行すべてを通りました。",
    "比較の画像。同じ試行で上流の StealthyFetcher と比べ、両方が取得できた 35 の URL すべてで速く、取得時間の中央値は27倍速く、メモリは40分の1、CPU 時間は39分の1、Cloudflare のページでは8.5倍速く、時間切れは0回、全試行の実時間は5.3分の1でした。",
  ],
};

const zh: DesignCopy = {
  ...en,
  title: "设计 | RustScrapling",
  description: "RustScrapling 为什么这样设计：原则、塑造抓取阶梯的决定，以及尚未决定的问题。",
  h1: "为什么这样设计。",
  lede: "RustScrapling 把每一个设计决定都记录在案：遇到了什么问题、选择了什么、测量了什么。本页是简要版：原则、塑造阶梯的决定，以及仍未确定的事项。",
  goalLabel: "目标",
  goal: "全面超越上游 Scrapling,并领先于其他所有抓取工具。",
  principlesTitle: "五条原则。",
  principles: [
    ["保持上游 API", "与 Scrapling v0.5 的兼容一直延伸到 API。只保留 CLI 和输出约定、或放弃兼容的方案，经讨论后都没有采用。"],
    ["主要用户是智能体", "设计上难以取舍时，选择 AI 智能体或研究流程更容易调用和解析的方案。"],
    ["成功率、速度、轻量", "人们对这类工具的不满归结为这三点，所以每项改动都按这三点评估。"],
    [
      "默认 Obscura,Chrome 只用于 Cloudflare",
      "Chrome 在 Scrapling 中承担的角色，由 Rust 编写的浏览器 Obscura 接替。唯独 Cloudflare 它过不去：这一条路径和上游一样使用 Chrome,并优化到极限。",
    ],
    ["不伪造成功", "结果要么是页面的真实内容，要么是带类型的失败(被拦截、正文过少、超时)。未实现的选项返回带类型的错误。"],
  ],
  archTitle: "11 个 crate,一个二进制。",
  archNote: "每一层都是独立的 crate,数据流程只需链接所需部分。",
  arch: [
    {
      layer: "接口",
      items: [
        ["cli", "rustscrapling / rscr 命令，兼容上游并扩展 research、--outline、--query、--stdin"],
        ["mcp", "MCP 服务器，19 个工具(上游 16 + auto_fetch、auth_status、auth_request)，支持 stdio 与 streamable HTTP"],
        ["daemon", "保持会话，并记住每个主机需要哪一层"],
      ],
    },
    {
      layer: "编排",
      items: [
        ["fetch", "阶梯:HTTP、浏览器、有界面浏览器，以及通行凭证复用"],
        ["spider", "由 TOML 规格驱动、有上限且可续跑的爬虫"],
      ],
    },
    {
      layer: "层级",
      items: [
        ["http", "模拟浏览器 TLS、支持 DoH 的 HTTP/2 客户端"],
        ["browser", "直接驱动 CDP:Obscura 与 Chrome for Testing"],
      ],
    },
    {
      layer: "内容",
      items: [
        ["dom", "HTML 解析与 DOM 树"],
        ["select", "CSS 与 XPath 选择"],
        ["adaptive", "页面改版后重新定位已保存的元素"],
        ["extract", "正文、Markdown 与文章提取"],
      ],
    },
  ],
  decisionsTitle: "塑造它的九个决定。",
  decisionsNote: "选自决策记录。每一条都链接到完整记录，包括测试与测量。",
  labels: { why: "问题", what: "决定", effect: "效果", record: "完整记录" },
  decisions: [
    {
      id: "D-007",
      title: "不用 Runtime.enable 驱动浏览器",
      why: "常见的 CDP 库会在每个页面启用 Runtime 域，而机器人检测能发现这一点(runtimeEnableLeak 检测)。",
      what: "RustScrapling 直接使用 CDP,只读取 Runtime.evaluate 的响应。即使用户自己执行脚本，也从不启用 Runtime 域。",
      effect: "仅包装 Chrome 的工具无法从外部隐藏的检测信号，在这里根本不会出现。",
    },
    {
      id: "D-041",
      title: "Chrome 只用于 Cloudflare",
      why: "Obscura 无法通过 Cloudflare 质询。在这些页面上它会空跑 30 秒求解器后超时(issue #37)。",
      what: "一旦确认是 Cloudflare 页面，阶梯就跳过 Obscura 直接使用 Chrome。其他页面仍用 Obscura。",
      effect: "基准测试中,Cloudflare 与机器人检测页面的 40 次试验全部成功。",
    },
    {
      id: "D-044",
      title: "有界面窗口只在遇到质询后使用",
      why: "有界面的 Chrome 窗口是最慢、最重的一层。",
      what: "自动升级只有在看到 Cloudflare 质询后才会进入这一层，不会因为正文过少或速度慢而使用。",
    },
    {
      id: "D-048",
      title: "按正文判断页面是否过薄",
      why: "菜单和页脚让空白的应用页面看起来已渲染,note.com 和 mercari 因此返回了空正文。",
      what: "页面是否过薄，按将要返回的正文量来衡量；浏览器会一直等到正文出现。",
      effect: "note.com 返回 1,906 字正文,mercari 返回 454 字。两者此前都失败。",
    },
    {
      id: "D-049",
      title: "通过 HTTP 复用 Cloudflare 通行凭证",
      why: "每次请求都用 Chrome 解质询，要花几秒钟和几百 MB 内存。",
      what: "Chrome 通过质询后，把它的 cf_clearance Cookie 连同与 Chrome 完全相同的 UA,交给 HTTP 客户端重新发送。",
      effect: "对该主机的下一次请求回到第一层。换用其他 UA 时，同一站点返回 403。",
    },
    {
      id: "D-050",
      title: "守护进程会定期遗忘",
      why: "一度需要浏览器的主机，之后可能不再需要(issue #42)。",
      what: "守护进程记住每个主机在哪一层成功，但在重启后以及每十分钟，会重新先试纯 HTTP。",
      effect: "在生产数据中,reddit 从浏览器层回到 HTTP,耗时 1.1 秒。",
    },
    {
      id: "D-047",
      title: "浏览器池，按内存轮换",
      why: "单个浏览器会让智能体的并行调用排队，长时间运行的浏览器还会不断膨胀。",
      what: "浏览器层使用进程池运行。内存超过上限的浏览器会在请求之间被替换。",
    },
    {
      id: "D-027",
      title: "内部网络保持关闭",
      why: "智能体会直接传入在网上找到的 URL。重定向、iframe 或页面自身的 fetch() 可能访问到 127.0.0.1。",
      what: "浏览器的所有流量都经过带检查的本地代理，代理对每个主机只解析一次并固定。设置 RUSTSCRAPLING_PUBLIC_ONLY 后,CLI 与守护进程也只访问公网地址(D-042)。",
      effect: "在 Obscura 和 Chrome 上，都封住了重定向、子资源和 DNS 重绑定。",
    },
    {
      id: "D-060",
      title: "LimitBreak 是开关，不是分支",
      why: "代理轮换、按站点的操作手册和质询钩子都很有用，但不应拖累默认行为。",
      what: "它们放在同一个二进制中。按站点的操作手册、代理轮换以及 low-load、reliability、research 三种配置默认可用；只有忽略 robots.txt 的 speed 配置和质询钩子需要 --limitbreak(D-062)。",
      effect: "关闭时的测量值与不含它的版本相同(中位数 11.9 ms、20.7 MB)。",
    },
  ],
  openTitle: "尚未决定。",
  openNote: "这些方案已被提出，但还没有决定是否采用。单独列出，以免被误认为当前设计。",
  open: [
    "取消逐层上升的阶梯，改为根据页面状态、主机历史和剩余预算选择下一步的单一决策器。",
    "以守护进程为核心,CLI 作为其前端。",
    "同时返回提取的正文与整个页面，由调用方选择(issue #39)。",
    "把扩展分为数据(操作手册、配置)与代码(代理、质询求解)(issue #47)。",
    "以由 50 个 URL 对比发展而来的固定评测集，作为衡量每项改进的标准。",
  ],
  mediaTitle: "分享用图片。",
  mediaNote: "按帖子尺寸制作,1600 × 900。所有数字都来自与本站相同的测量数据。",
  download: "下载 PNG",
  mediaAlt: [
    "性能图。在 195 次冷启动试验中,RustScrapling 成功率 97.4%,中位数 0.30 秒,38 MB;StealthyFetcher 为 87.2%、8.07 秒、1,512 MB。快 27 倍,轻 40 倍。",
    "概览图。RustScrapling 吉祥物与抓取阶梯:190 次成功中 HTTP 占 140 次,Obscura 浏览器占 50 次,Chrome 通过了全部 40 次 Cloudflare 试验。",
    "对比图。在相同试验中对比上游 StealthyFetcher:两者都成功的 35 个 URL 全部更快，中位耗时快 27 倍，内存少 40 倍,CPU 少 39 倍,Cloudflare 页面快 8.5 倍，零超时，总耗时少 5.3 倍。",
  ],
};

export const DESIGN: Record<Lang, DesignCopy> = { en, ja, zh };
