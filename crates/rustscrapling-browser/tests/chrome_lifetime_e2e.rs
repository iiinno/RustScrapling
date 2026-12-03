//! A launched Chrome lives no longer than its owner and stays in its owner's
//! cgroup (`#[ignore]`; the Chrome jobs run this file with `--ignored`).
//!
//! Before this was enforced, every test binary that exited with a client
//! still alive left a whole Chrome behind (about 1 GB each), and the daemon's
//! Chrome moved itself out of the service's cgroup, so the service's
//! MemoryMax did not count it and stopping the service did not stop it.

#![cfg(target_os = "linux")]

use rustscrapling_browser::{BrowserClient, LaunchOptions};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn chrome_binary() -> Option<PathBuf> {
    [
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
        "CHROME_FOR_TESTING",
        "RUSTSCRAPLING_CHROME_PATH",
        "SCRAPLING_EXECUTABLE_PATH",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    .filter(|path| path.is_file())
    .chain(
        ["/usr/bin/google-chrome", "/usr/bin/chromium"]
            .into_iter()
            .map(PathBuf::from)
            .filter(|path| path.is_file()),
    )
    .next()
}

fn endpoint_port(endpoint: &str) -> u16 {
    let authority = endpoint
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .expect("endpoint has an authority");
    authority
        .rsplit(':')
        .next()
        .and_then(|port| port.parse().ok())
        .expect("endpoint has a port")
}

/// The direct child of this process that is the launched Chrome. It is
/// found by its launch switch, not its executable: `/usr/bin/google-chrome`
/// is a wrapper script that execs `/opt/google/chrome/chrome`.
fn chrome_child() -> Option<u32> {
    let me = std::process::id();
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // The command name may hold spaces; the fields after it do not.
            let ppid: u32 = stat
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()?;
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            // Chrome rewrites its argv into one space-separated string, so
            // look for the switch anywhere in it.
            let switch = b"--remote-debugging-port=0";
            let launched = cmdline.windows(switch.len()).any(|part| part == switch);
            (ppid == me && launched).then_some(pid)
        })
}

fn cgroup_of(pid: &str) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("cgroup is readable")
}

/// A client that is never dropped (a test binary exiting, a caller's
/// timeout, a crash) must not leave its Chrome running.
#[test]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
fn chrome_does_not_outlive_the_thread_that_launched_it() {
    let chrome = chrome_binary().expect("Chrome binary");
    let port = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let client = BrowserClient::launch(LaunchOptions::new(chrome))
                .await
                .expect("Chrome launches");
            let port = endpoint_port(client.cdp_endpoint());
            // Skip Drop and its kill, as an abrupt exit would.
            std::mem::forget(client);
            port
        })
    })
    .join()
    .expect("launch thread");
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
        assert!(
            Instant::now() < deadline,
            "Chrome kept serving CDP after the thread that owned it exited"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// With a session bus Chrome moves itself into its own systemd scope about
/// 70 ms after DevTools is ready. Run this with `DBUS_SESSION_BUS_ADDRESS`
/// set to a live bus; without one it passes either way.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
async fn chrome_stays_in_the_cgroup_of_its_owner() {
    let chrome = chrome_binary().expect("Chrome binary");
    let client = BrowserClient::launch(LaunchOptions::new(chrome))
        .await
        .expect("Chrome launches");
    let pid = chrome_child().expect("Chrome is a child of this process");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let chrome_cgroup = cgroup_of(&pid.to_string());
    client.shutdown().await.expect("shutdown");
    assert_eq!(chrome_cgroup, cgroup_of("self"));
}
