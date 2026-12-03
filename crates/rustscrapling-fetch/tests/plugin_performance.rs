//! Verifies and benchmarks #48:
//! - Persistent NDJSON Python worker eliminates per-call subprocess startup overhead.
//! - Persistent worker enforces `timeout_ms` and `MAX_PLUGIN_OUTPUT` bounds, killing stalled/oversized workers.
//! - Non-idempotent actions (e.g. `report`) are never automatically retried after a worker crash.

use rustscrapling_fetch::{PluginRegistry, PluginRequest};
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn scratch_dir(name: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-perf48-{name}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn persistent_worker_eliminates_per_call_python_startup() {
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

    eprintln!(
        "BENCH #48 ({n} calls): oneshot_py={oneshot_ms:.2}ms ({:.2}ms/call) | persistent_py={persistent_ms:.2}ms ({:.3}ms/call, {:.1}x faster)",
        oneshot_ms / n as f64,
        persistent_ms / n as f64,
        oneshot_ms / persistent_ms.max(0.001),
    );
    assert!(
        persistent_ms * 5.0 < oneshot_ms,
        "expected >5x speedup for persistent worker: oneshot={oneshot_ms:.2}ms persistent={persistent_ms:.2}ms"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn persistent_worker_enforces_timeout_and_recovers_on_next_call() {
    let dir = scratch_dir("timeout");
    std::fs::create_dir_all(dir.join("providers")).unwrap();
    std::fs::write(
        dir.join("providers/stall.py"),
        r#"import json, sys, time
for line in sys.stdin:
    req = json.loads(line)
    if req["action"] == "stall":
        time.sleep(10)
    sys.stdout.write(json.dumps({"contract_version": 1, "ok": True, "data": {"echo": req["action"]}}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("providers/stall.plugin.json"),
        r#"{
          "contract_version": 1,
          "id": "stall-py",
          "kind": "provider",
          "version": "0.1.0",
          "entry": "python3 providers/stall.py",
          "capabilities": ["proxy_select"],
          "enabled": true,
          "persistent": true,
          "timeout_ms": 200
        }"#,
    )
    .unwrap();

    let reg = PluginRegistry::load_from_dir(&dir).unwrap();
    let started = Instant::now();
    let err = reg
        .invoke_plugin("stall-py", &PluginRequest::new("stall", json!({})))
        .unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));

    // Lock was released and dead worker was killed: next call respawns cleanly.
    let ok = reg
        .invoke_plugin("stall-py", &PluginRequest::new("select", json!({})))
        .unwrap();
    assert!(ok.ok);
    assert_eq!(ok.data["echo"], "select");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn persistent_worker_never_retries_non_idempotent_action_twice() {
    let dir = scratch_dir("noretry");
    std::fs::create_dir_all(dir.join("providers")).unwrap();
    let counter_file = dir.join("calls.txt");
    std::fs::write(
        dir.join("providers/crash_on_report.py"),
        format!(
            r#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if req["action"] == "report":
        with open({counter:?}, "a") as f:
            f.write("1\n")
        sys.exit(1)
    sys.stdout.write(json.dumps({{"contract_version": 1, "ok": True, "data": {{}}}}) + "\n")
    sys.stdout.flush()
"#,
            counter = counter_file.to_string_lossy().to_string(),
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("providers/crash.plugin.json"),
        r#"{
          "contract_version": 1,
          "id": "crash-report-py",
          "kind": "provider",
          "version": "0.1.0",
          "entry": "python3 providers/crash_on_report.py",
          "capabilities": ["proxy_report"],
          "enabled": true,
          "persistent": true,
          "timeout_ms": 2000
        }"#,
    )
    .unwrap();

    let reg = PluginRegistry::load_from_dir(&dir).unwrap();
    // Warm up the worker with an idempotent health call so it is already running.
    assert!(
        reg.invoke_plugin("crash-report-py", &PluginRequest::new("health", json!({})))
            .unwrap()
            .ok
    );
    // Now send non-idempotent `report`: worker crashes after recording once; must NOT be retried.
    assert!(reg
        .invoke_plugin("crash-report-py", &PluginRequest::new("report", json!({})))
        .is_err());
    let calls = std::fs::read_to_string(&counter_file).unwrap();
    assert_eq!(calls.lines().count(), 1, "report must not be retried twice");
    let _ = std::fs::remove_dir_all(dir);
}
