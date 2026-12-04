//! `RUSTSCRAPLING_PUBLIC_ONLY`: a process-wide switch that limits every fetch
//! to public destinations (issue #44, D-042).
//!
//! The research stack hands this binary URLs that came from search results and
//! agents. Its router checks only the first URL, so a redirect or a page's own
//! requests could reach the loopback services next to it. With the switch on,
//! the HTTP tier refuses internal destinations at connect time (D-014/D-023),
//! every launched browser sends its traffic through the D-027 egress guard, and
//! the MCP executor hosted by the daemon runs under `block_private`.

use rustscrapling_http::HttpOptions;

const VARIABLE: &str = "RUSTSCRAPLING_PUBLIC_ONLY";

/// Whether the switch is on. Unset, empty, `0`, `false`, `no` and `off` turn it
/// off; any other value turns it on, so a typo never opens the guard.
pub fn public_only() -> bool {
    std::env::var_os(VARIABLE).is_some_and(|value| switch_on(&value.to_string_lossy()))
}

fn switch_on(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// Apply the switch to an HTTP client. The environment's proxy is not
/// consulted (a proxy resolves the destination itself, so the checked
/// addresses would not be the dialled ones), and an explicit proxy is refused
/// by the client as a typed error.
pub fn guard_http(options: &mut HttpOptions) {
    if public_only() {
        options.block_internal_destinations = true;
        options.direct = true;
    }
}

/// The MCP executor's destination policy under the switch.
pub fn mcp_policy(
    mut policy: rustscrapling_mcp::NetworkPolicy,
) -> rustscrapling_mcp::NetworkPolicy {
    if public_only() {
        policy.block_private = true;
    }
    policy
}

/// An MCP backend with the switch applied, for callers that used the default.
pub fn mcp_backend() -> rustscrapling_mcp::RuntimeBackend {
    rustscrapling_mcp::RuntimeBackend::with_policy(mcp_policy(Default::default()))
}

/// The process's MCP server, for callers that used `RustScraplingMcp::default()`.
pub fn mcp_server() -> rustscrapling_mcp::RustScraplingMcp {
    mcp_server_with_limitbreak(None)
}

/// The process's MCP server with an optional opt-in LimitBreak runtime (D-060).
pub fn mcp_server_with_limitbreak(
    limitbreak: Option<std::sync::Arc<rustscrapling_fetch::LimitBreakRuntime>>,
) -> rustscrapling_mcp::RustScraplingMcp {
    rustscrapling_mcp::RustScraplingMcp::with_backend(std::sync::Arc::new(
        mcp_backend().with_limitbreak(limitbreak),
    ))
}

#[cfg(test)]
mod tests {
    use super::switch_on;

    #[test]
    fn only_explicit_off_values_open_the_guard() {
        for off in ["", "0", "false", "No", " off "] {
            assert!(!switch_on(off), "{off:?}");
        }
        for on in ["1", "true", "yes", "on", "ture"] {
            assert!(switch_on(on), "{on:?}");
        }
    }
}
