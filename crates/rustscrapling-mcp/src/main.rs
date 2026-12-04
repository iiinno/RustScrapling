//! Run the stage-7 MCP server over newline-delimited stdio JSON-RPC.
use rustscrapling_fetch::{LimitBreakConfig, LimitBreakRuntime};
use rustscrapling_mcp::{serve_stdio, RuntimeBackend, RustScraplingMcp};
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let limitbreak = match LimitBreakConfig::from_flags_and_env(false, None)? {
        Some(cfg) => Some(Arc::new(LimitBreakRuntime::load(cfg)?)),
        None => None,
    };
    let backend = RuntimeBackend::new().with_limitbreak(limitbreak);
    serve_stdio(RustScraplingMcp::with_backend(Arc::new(backend))).await
}
