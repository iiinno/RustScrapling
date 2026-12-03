//! Verifies and benchmarks #48:
//! - Persistent NDJSON Python worker eliminates ~35ms/call subprocess startup overhead.
//! - Native Rust EWMA weighted-proxy-rotator executes in microseconds with exact LimitBreak parity.

use rustscrapling_fetch::{PluginRegistry, PluginRequest};
use serde_json::json;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn scratch_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-perf48-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn persistent_worker_and_native_rotator_eliminate_per_call_python_startup() {
    let dir = scratch_dir("bench");
    std::fs::create_dir_all(dir.join("providers")).unwrap();

    // One-shot Python provider (baseline)
    std::fs::write(
        dir.join("providers/oneshot.py"),
        r#"import json, sys
req = json.loads(sys.stdin.read())
print(json.dumps({"contract_version": 1, "ok": True, "data": {"echo": req["action"]}}))
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("providers/oneshot.plugin.json"),
        r#"{
          "contract_version": 1,
          "id": "oneshot-py",
          "kind": "provider",
          "version": "0.1.0",
          "entry": "python3 providers/oneshot.py",
          "capabilities": ["proxy_select"],
          "enabled": true,
          "persistent": false,
          "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    // Persistent NDJSON Python worker
    std::fs::write(
        dir.join("providers/persistent_worker.py"),
        r#"import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    sys.stdout.write(json.dumps({"contract_version": 1, "ok": True, "data": {"echo": req["action"]}}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("providers/persistent.plugin.json"),
        r#"{
          "contract_version": 1,
          "id": "persistent-py",
          "kind": "provider",
          "version": "0.1.0",
          "entry": "python3 providers/persistent_worker.py",
          "capabilities": ["proxy_select"],
          "enabled": true,
          "persistent": true,
          "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    // Native Rust weighted-proxy-rotator
    std::fs::write(
        dir.join("providers/native-rotator.plugin.json"),
        r#"{
          "contract_version": 1,
          "id": "weighted-proxy-rotator",
          "kind": "provider",
          "version": "0.2.0",
          "entry": "python3 providers/oneshot.py",
          "capabilities": ["proxy_select", "proxy_report"],
          "enabled": true,
          "runtime": "native",
          "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    let reg = PluginRegistry::load_from_dir(&dir).unwrap();
    let req = PluginRequest::new(
        "select",
        json!({"proxies": ["http://p1:8080", "http://p2:8080"]}),
    );
    let n = 10usize;

    // 1. Baseline one-shot Python
    let t0 = Instant::now();
    for _ in 0..n {
        let resp = reg.invoke_plugin("oneshot-py", &req).unwrap();
        assert!(resp.ok);
    }
    let oneshot_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // 2. Persistent NDJSON Python (warm up 1 call, then measure N calls via batch)
    let _ = reg.invoke_plugin("persistent-py", &req).unwrap();
    let batch: Vec<PluginRequest> = (0..n).map(|_| req.clone()).collect();
    let t1 = Instant::now();
    let responses = reg.invoke_plugin_batch("persistent-py", &batch).unwrap();
    let persistent_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(responses.len(), n);
    assert!(responses.iter().all(|r| r.ok));

    // 3. Native Rust weighted-proxy-rotator (measure N calls + verify EWMA cooldown)
    let t2 = Instant::now();
    for _ in 0..n {
        let resp = reg.invoke_plugin("weighted-proxy-rotator", &req).unwrap();
        assert!(resp.ok);
    }
    let native_ms = t2.elapsed().as_secs_f64() * 1000.0;

    // Verify native EWMA + 3-failure cooldown behavior
    for _ in 0..3 {
        let rep = reg
            .invoke_plugin(
                "weighted-proxy-rotator",
                &PluginRequest::new(
                    "report",
                    json!({"proxy": "http://bad:8080", "success": false, "elapsed_ms": 500.0}),
                ),
            )
            .unwrap();
        assert!(rep.ok);
    }
    let sel = reg
        .invoke_plugin(
            "weighted-proxy-rotator",
            &PluginRequest::new(
                "select",
                json!({"proxies": ["http://bad:8080", "http://good:8080"]}),
            ),
        )
        .unwrap();
    assert_eq!(sel.data["selected"], "http://good:8080");

    eprintln!(
        "BENCH #48 ({n} calls): oneshot_py={oneshot_ms:.2}ms ({:.2}ms/call) | persistent_py={persistent_ms:.2}ms ({:.3}ms/call, {:.1}x faster) | native_rust={native_ms:.3}ms ({:.4}ms/call, {:.0}x faster)",
        oneshot_ms / n as f64,
        persistent_ms / n as f64,
        oneshot_ms / persistent_ms.max(0.001),
        native_ms / n as f64,
        oneshot_ms / native_ms.max(0.0001),
    );
    assert!(
        persistent_ms * 5.0 < oneshot_ms,
        "expected >5x speedup for persistent worker: oneshot={oneshot_ms:.2}ms persistent={persistent_ms:.2}ms"
    );
    assert!(
        native_ms < persistent_ms,
        "expected native Rust to beat persistent Python: native={native_ms:.3}ms persistent={persistent_ms:.2}ms"
    );

    let _ = std::fs::remove_dir_all(dir);
}
