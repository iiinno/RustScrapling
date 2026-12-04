"""verdict.py と report.py の小さな単体試験 (ネットワーク不要)。`python3 bench/fair/test_verdict.py`。"""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from report import percentile, wilson  # noqa: E402
from verdict import classify_error_text, decide  # noqa: E402

E = {"expected_text": "Hello", "min_text_chars": 5, "allowed_status": [200]}


def v(res=None, **kw):
    return decide(E, res, **kw)


def main():
    assert v({"status": 200, "text": "Hello world"})["verdict"] == "ok"
    assert v({"status": 200, "text": "Just a moment... Hello"})["verdict"] == "captcha"
    assert v({"status": 403, "text": "nope"})["verdict"] == "block"
    assert v({"status": 429, "text": ""})["verdict"] == "throttle"
    assert v({"status": 200, "text": "other page"})["verdict"] == "empty"
    assert v({"status": 200, "text": "Hi"})["verdict"] == "empty"  # 下限未満
    assert v({"status": 404, "text": "Hello world"})["verdict"] == "block"  # 状態だけで ok にしない
    assert v({"status": 200, "text": "Before you continue to X"})["verdict"] == "consent"
    assert v({"status": 503, "text": "x"})["verdict"] == "error"
    d = v({"status": None, "text": "", "error": {"kind": "dns", "message": "x"}})
    assert d["verdict"] == "error" and d["error_route"] is True
    d = v({"status": None, "text": "", "error": {"kind": "other", "message": "x"}})
    assert d["verdict"] == "error" and d["error_route"] is False
    assert v({"status": None, "text": "", "error": {"kind": "timeout", "message": "x"}})["verdict"] == "timeout"
    assert v(harness_timeout=True)["verdict"] == "timeout"
    assert v(None)["verdict"] == "error"
    assert classify_error_text("net::ERR_NAME_NOT_RESOLVED") == "dns"
    assert classify_error_text("Connection refused") == "route"
    assert classify_error_text("Timeout 30000ms exceeded") == "timeout"
    assert percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 90) == 9
    lo, hi = wilson(30, 30)
    assert 0.88 < lo < 0.9 and hi == 1.0 or hi > 0.99
    print("ok")


if __name__ == "__main__":
    main()
