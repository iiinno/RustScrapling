//! `rustscrapling mcp` command handler.

use serde_json::json;

use crate::cli_args::McpArgs;

pub(crate) fn run_mcp(args: McpArgs) -> Result<(), String> {
    let lb = args.limitbreak.resolve()?;
    let typed = |kind: &str, message: String, hint: &str| {
        json!({"schema_version":1,"error":{"kind":kind,"message":message,"hint":hint}}).to_string()
    };
    if let Some(path) = &args.executable_path {
        // The browser tools read this as the server-wide default executable.
        std::env::set_var("SCRAPLING_EXECUTABLE_PATH", path);
    }
    let token = args.auth_token.clone().or_else(|| {
        std::env::var(rustscrapling_mcp::http_transport::MCP_AUTH_TOKEN_ENV)
            .ok()
            .filter(|t| !t.is_empty())
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| {
            typed(
                "runtime",
                "Tokio runtime initialization failed".into(),
                "Retry",
            )
        })?;
    let exposed = args.http
        && !matches!(
            args.host.as_str(),
            "127.0.0.1" | "localhost" | "::1" | "[::1]"
        );
    let policy = crate::policy::mcp_policy(rustscrapling_mcp::NetworkPolicy {
        block_private: exposed && !args.allow_private_network,
        allowed_internal_hosts: args.allow_internal_host.clone(),
    });
    let server = rustscrapling_mcp::RustScraplingMcp::with_backend(std::sync::Arc::new(
        rustscrapling_mcp::RuntimeBackend::with_policy(policy)
            .with_limitbreak(lb)
            .with_chrome_no_sandbox(args.chrome_no_sandbox),
    ));
    if !args.http {
        if token.is_some() {
            eprintln!("WARNING: The authentication token only applies to the streamable-http transport, so it's ignored with stdio.");
        }
        return runtime
            .block_on(rustscrapling_mcp::serve_stdio(server))
            .map_err(|e| typed("mcp", e.to_string(), "Check the MCP client"));
    }
    let options = rustscrapling_mcp::http_transport::HttpServeOptions {
        host: args.host,
        port: args.port,
        auth_token: token,
        allowed_hosts: args.allowed_host,
        allow_unauthenticated: args.no_auth,
    };
    rustscrapling_mcp::http_transport::check_auth_policy(&options).map_err(|message| {
        typed(
            "invalid_arguments",
            message,
            "Pass --auth-token or --no-auth",
        )
    })?;
    runtime
        .block_on(rustscrapling_mcp::http_transport::serve_http(
            server,
            options,
            |address| {
                eprintln!("MCP streamable-http server listening on http://{address}/mcp");
            },
        ))
        .map_err(|message| typed("mcp", message, "Check the host and port"))
}
