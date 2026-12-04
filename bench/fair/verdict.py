"""1 試行の判定 (ok/captcha/consent/block/throttle/empty/error/timeout)。標準ライブラリのみ。

issue #94 の規則:
- HTTP の状態だけでは ok にしない。ok は「状態が許容範囲」「expected_text が本文にある」
  「見える文字が下限以上」「確認画面の文言がない」を全部満たすときだけ。
- DNS や経路の失敗は error の中で error_route として別に数える。
"""
from __future__ import annotations

VERDICTS = ("ok", "captcha", "consent", "block", "throttle", "empty", "error", "timeout")

# 確認画面 (チャレンジ) の文言。小文字で比べる。通常のページに出にくい長めの句だけを置く。
CAPTCHA_MARKERS = (
    "just a moment",
    "verify you are human",
    "verifying you are human",
    "checking your browser",
    "checking if the site connection is secure",
    "attention required",
    "enable javascript and cookies to continue",
    "are you a robot",
    "press & hold to confirm you are a human",
    "please complete the security check",
    "ボットではないことを確認",
    "人間であることを確認",
)

# 同意画面 (cookie / consent の壁)。バナーが付いただけの正常なページを誤判定しないよう、
# expected_text が見つからないときだけ consent と判定する。
CONSENT_MARKERS = (
    "before you continue to",
    "accept all cookies",
    "we value your privacy",
    "consent.youtube.com",
    "同意して続行",
    "cookieの使用に同意",
)

BLOCK_MARKERS = (
    "access denied",
    "you have been blocked",
    "request blocked",
    "forbidden",
    "アクセスが拒否",
)

# error_kind のうち、取得層ではなく経路 (DNS・接続・TLS・プロキシ) の失敗とみなすもの。
ROUTE_KINDS = ("dns", "route")

_DNS_HINTS = (
    "could not resolve host", "name resolution", "name or service not known", "err_name_not_resolved",
    "getaddrinfo", "dns error", "failed to lookup address", "no address associated", "nodename nor servname",
    "temporary failure in name resolution", "ns_error_unknown_host", "dns_probe",
)
_ROUTE_HINTS = (
    "connection refused", "err_connection_refused", "err_connection_reset", "err_connection_closed",
    "err_connection_timed_out", "err_internet_disconnected", "err_network_changed", "err_address_unreachable",
    "err_proxy", "network is unreachable", "no route to host", "failed to connect", "could not connect",
    "connection reset", "ssl connect error", "err_ssl", "err_cert", "tls handshake", "ns_error_net",
    "ns_error_connection_refused",
)
_TIMEOUT_HINTS = ("timeout", "timed out", "time out", "deadline")


def classify_error_text(text: str) -> str:
    """例外文やエラー文から error_kind を決める: dns / route / timeout / other。"""
    t = (text or "").lower()
    if any(h in t for h in _DNS_HINTS):
        return "dns"
    if any(h in t for h in _ROUTE_HINTS):
        return "route"
    if any(h in t for h in _TIMEOUT_HINTS):
        return "timeout"
    return "other"


def _contains(text_lower: str, needles) -> bool:
    return any(n in text_lower for n in needles)


def decide(entry: dict, result: dict | None, *, harness_timeout: bool = False,
           harness_error: str | None = None) -> dict:
    """entry: urls.toml の 1 件。result: adapter の JSON (None なら起動か出力に失敗)。

    戻り値: {"verdict", "error_route", "error_kind", "expected_found", "text_chars"}
    """
    out = {"verdict": "error", "error_route": False, "error_kind": None,
           "expected_found": False, "text_chars": 0}
    if harness_timeout:
        out.update(verdict="timeout", error_kind="timeout")
        return out
    if result is None:
        out.update(error_kind="harness:" + (harness_error or "no_output"))
        return out

    text = result.get("text") or ""
    out["text_chars"] = len(text.strip())
    err = result.get("error")
    status = result.get("status")
    low = text.lower()
    out["expected_found"] = bool(entry["expected_text"]) and entry["expected_text"].lower() in low

    if err and not text.strip() and not status:
        kind = err.get("kind") or classify_error_text(err.get("message", ""))
        if kind == "timeout":
            out.update(verdict="timeout", error_kind="timeout")
            return out
        out.update(verdict="error", error_kind=kind)
        if kind in ROUTE_KINDS:
            out["error_route"] = True
        return out

    if _contains(low, CAPTCHA_MARKERS):
        out["verdict"] = "captcha"
        return out
    if status == 429:
        out["verdict"] = "throttle"
        return out
    if not out["expected_found"] and _contains(low, CONSENT_MARKERS):
        out["verdict"] = "consent"
        return out
    if status in (401, 403, 451) or (isinstance(status, int) and 400 <= status < 500):
        out["verdict"] = "block"
        return out
    if isinstance(status, int) and status >= 500:
        out.update(verdict="error", error_kind=f"http_{status}")
        return out
    if not isinstance(status, int) or status == 0:
        out.update(verdict="error", error_kind="no_status")
        return out
    if status not in entry.get("allowed_status", [200]):
        out["verdict"] = "empty"
        return out
    if (not out["expected_found"]) and _contains(low, BLOCK_MARKERS) and out["text_chars"] < 2000:
        out["verdict"] = "block"
        return out
    if out["expected_found"] and out["text_chars"] >= entry["min_text_chars"]:
        out["verdict"] = "ok"
        return out
    out["verdict"] = "empty"
    return out
